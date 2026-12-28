//! Optional owner invitation mail. No deferred sends and no access tokens
//! in the panel, database or delivery receipt.
use super::*;
use std::sync::Arc;

/// An authenticated, single-account mail route owned by the embedding host.
/// Implementations must refuse a changed or signed-out owner. Use the same
/// request ID for any authentication refresh and retry, with a 15s deadline.
pub trait InvitationMail: Send + Sync {
    fn send(&self, request_id: &str, to: &str, agent_name: &str) -> Result<bool>;
}

impl Host {
    pub(crate) fn invitation_binding(&self) -> Option<Arc<account::Binding>> {
        self.team_session.lock().ok()?.clone()
    }

    pub(crate) fn mail_invitations(&self, original:Option<Arc<account::Binding>>,
        bot:&str, ids:&[&str]) -> bool {
        if ids.is_empty() || ids.len() > MAX_SHARES { return false; }
        let Some(binding) = original else { return false };
        let Some(sender) = binding.mail.as_ref() else { return false };
        let mut sent = true;
        for &id in ids {
            let invite = self.with_tables(DDL, |t| {
                sharer(t,&Audience::Owner)?;
                crate::store::require_enabled(t,bot)?;
                let share = find(t,bot,id)?.filter(|s| s.kind == ShareKind::Invite
                    && s.account.is_none() && s.declined_at.is_none() && s.accepted_at.is_none())
                    .ok_or_else(||fault("share_missing"))?;
                let mut key = new_id(t)?.into_bytes();
                // SQLite supplies 16 random bytes as lower-case hex.
                key[12] = b'4';
                key[16] = b"89ab"[(key[16] & 3) as usize];
                let key = String::from_utf8(key).map_err(|_|fault("storage_error"))?;
                let request = format!("{}-{}-{}-{}-{}", &key[..8], &key[8..12],
                    &key[12..16], &key[16..20], &key[20..]);
                Ok((request,share.email,bot_name(t,bot)?))
            });
            let Ok((request,email,name)) = invite else { sent=false; continue };
            if !self.invitation_binding().is_some_and(|active| Arc::ptr_eq(&binding,&active)) { return false; }
            // The local transaction has committed. A rejected email never
            // removes the share or triggers an automatic resend.
            sent &= sender.send(&request,&email,&name).unwrap_or(false);
        }
        sent
    }
}
