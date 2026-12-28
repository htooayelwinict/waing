//! Provider network code for the Bots host, behind one provider-neutral seam.
//!
//! A provider turns its own wire format into [`Update`]s and sends replies. It never
//! decides admission, never stores anything and never runs a turn: the host does that.
//! Telegram long polling is the first provider; see `docs/superpowers/specs` for the
//! table of what the others need.
mod http;
pub mod composio;
pub mod discord;
pub mod github;
pub mod google;
pub mod lark;
pub mod linear;
pub mod rest;
pub mod signature;
pub mod slack;
pub mod telegram;
pub mod webhook;
pub mod ws;
pub use http::{Failure, Origin};
use std::time::Duration;

/// One inbound item in provider order. `id` grows with every update the provider
/// offers. An update this seam cannot read still has an id, so the stream moves past
/// it, but it carries no message and can start nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Update {
    pub id: i64,
    pub message: Option<Inbound>,
}
/// A text message as the provider authenticated it. Who may use it is decided later.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inbound {
    /// Stable across redeliveries of the same message, also under a new update id.
    pub event: String,
    /// Where a reply goes. Opaque to the host.
    pub thread: String,
    pub sender: Option<Sender>,
    /// A one-to-one chat with the bot.
    pub direct: bool,
    pub text: String,
    /// Unix seconds, as the provider stamped it.
    pub sent_at: i64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sender {
    pub id: String,
    pub bot: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollError {
    /// The credential was refused. Polling stops until it changes.
    Unauthorized,
    /// Another client is reading this stream. Polling stops.
    Conflict,
    RateLimited(Duration),
    /// Network or provider trouble. Try again later.
    Unavailable,
}
/// What one send attempt came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The provider's own receipt for the posted message.
    Accepted(String),
    /// The provider refused it for good.
    Refused,
    /// It may have been posted. Never send it again on its own.
    Unknown,
    /// Nothing reached the provider. It may be sent later.
    NotSent,
}
/// The seam every provider implements. Calls block; the caller owns the loop.
pub trait Provider {
    /// Short name used as the event origin, such as `telegram`.
    fn origin(&self) -> &'static str;
    /// The provider's public id for this account. Never a credential.
    fn account(&self) -> &str;
    /// Public scope within the account. Independent subscriptions need independent cursors.
    fn installation(&self) -> &str {
        "long-poll"
    }
    /// A host-owned record of message identities that influence topic routing.
    /// Stateless providers do not need this.
    fn bind_topic_claims(&mut self, _claims: Box<dyn telegram::TopicClaims>) {}
    /// Addressing facts for a group update in the last Telegram poll.
    fn telegram_group(&self, _update_id: i64) -> Option<telegram::GroupAddress> {
        None
    }
    /// Metadata attached to the current authenticated Socket Mode update.
    fn slack_files(&self, _id:i64)->&[slack::FileMetadata] {&[]}
    /// Authenticated Lark facts live only for the current provider update.
    fn lark_mention(&self, _id: i64) -> bool { false }
    fn lark_card(&self, _id: i64) -> Option<&lark::CardAction> { None }
    fn lark_send_card(&mut self, _thread: &str, _card:&serde_json::Value, _uuid:&str) -> Sent {
        Sent::Refused
    }
    /// Safe diagnostics for the most recent send. Never contains a response body.
    fn last_send(&self) -> Option<&rest::SendDetail> {
        None
    }
    /// Updates after `after`, waiting up to `wait` for the first. Passing `after`
    /// acknowledges every update up to it, so pass only what the host has saved.
    /// Ids only grow: once the host has finished an id, an update with a lower id is
    /// never read, so a provider must not give a new message an id below one it
    /// has already offered.
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError>;
    /// Post `text` to `thread` once.
    fn send(&mut self, thread: &str, text: &str) -> Sent;
    /// Tell a provider that acknowledges on receipt that update `id` is finished.
    /// The host calls it only once that update's record and cursor are saved, and
    /// again for an update the provider offers again. A provider acknowledged by its
    /// next poll, such as Telegram, needs nothing here.
    fn acknowledge(&mut self, id: i64) {
        let _ = id;
    }
}
