//! A single provider turn with an injected HTTP adapter. The adapter owns the
//! trusted endpoint, authentication headers and cancellable transport. It never
//! supplies a URL via an untrusted model or a completion payload.
use super::*;
use crate::{
    credentials::{RefreshFailed, Request, Resolved, Store},
    models::providers::{Provider, normalize, providers},
};

pub struct Reply {
    pub status: u16,
    pub bytes: Vec<u8>,
}
pub struct Exchange {
    profile: &'static Provider,
    protocol: Protocol,
    model: String,
    auth: Resolved,
}
impl Exchange {
    /// Resolve again on each turn so logout and account changes become visible.
    pub fn bind(
        s: &Store,
        auth: Request<'_>,
        model: &str,
        clock: impl Fn() -> u64,
        refresh: impl FnOnce(&Value) -> Result<Value, RefreshFailed>,
    ) -> Result<Self, Error> {
        if model.trim().is_empty() || model.chars().any(char::is_control) {
            return Err(Error::Invalid);
        }
        let id = normalize(auth.provider);
        let profile = providers()
            .iter()
            .find(|p| p.id == id)
            .ok_or(Error::Unsupported)?;
        let protocol = Protocol::new(profile.api)?;
        let auth = s
            .resolve(
                Request {
                    provider: profile.id,
                    key_names: profile.credential_names,
                    keyless_endpoint: profile.auth_type == "optional" && auth.keyless_endpoint,
                    ..auth
                },
                clock,
                refresh,
            )
            .map_err(|_| Error::Unavailable)?;
        Ok(Self {
            profile,
            model: model.into(),
            protocol,
            auth,
        })
    }
    pub fn profile(&self) -> &'static Provider {
        self.profile
    }
    /// Supply a provider-specific body. Never retry after provisional output or
    /// an ambiguous transfer. A refusal's error text carries what the provider said,
    /// masked and bounded; it never carries key material.
    pub fn run(
        &self,
        body: Value,
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        send: impl FnMut(Protocol, &Value, &Resolved) -> Reply,
    ) -> Response {
        let mut response = self.turn(body, abort, emit, send);
        // Error text leaves the crate here, with the key and credential patterns masked.
        let key = self.auth.secret().map_or("", |secret| secret.expose());
        crate::openai::transport::mask_error(&mut response.message.fields, key);
        response
    }
    fn turn(
        &self,
        mut body: Value,
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        mut send: impl FnMut(Protocol, &Value, &Resolved) -> Reply,
    ) -> Response {
        let fail = |message: &str| Response {
            message: Message {
                role: "assistant".into(),
                fields: serde_json::Map::from_iter([
                    ("content".into(), json!([])),
                    (
                        "stop_reason".into(),
                        json!(if abort.load(Ordering::SeqCst) {
                            "aborted"
                        } else {
                            "error"
                        }),
                    ),
                    ("error_message".into(), json!(message)),
                ]),
            },
            events: vec!["start", "error"],
        };
        if !body.is_object() || body.get("model").is_some_and(|m| m != &self.model) {
            return fail("Invalid provider request");
        }
        let mut shrunk = false;
        let mut replay = false;
        loop {
            if abort.load(Ordering::SeqCst) {
                return fail("Cancelled");
            }
            let reply = send(self.protocol, &body, &self.auth);
            if abort.load(Ordering::SeqCst) {
                return fail("Cancelled");
            }
            if reply.bytes.len() > MAX {
                return fail("Response too large");
            }
            if !transport::Acceptance::for_protocol(self.protocol).accepts(reply.status) {
                if reply.status == 400
                    && !replay
                    && !shrunk
                    && let Some(next) = recover(
                        self.protocol,
                        &body,
                        400,
                        &String::from_utf8_lossy(&reply.bytes),
                        false,
                    )
                {
                    body = next;
                    shrunk = true;
                    continue;
                }
                let key = self.auth.secret().map_or("", |secret| secret.expose());
                let mut refused = fail(&crate::openai::transport::refusal_text(
                    self.protocol.named(),
                    reply.status,
                    &reply.bytes,
                    key,
                ));
                // Only a refusal that cannot change settles the retry; for
                // the rest the engine reads the words, as the reference does.
                let verdict = crate::openai::transport::Verdict::Refused {
                    status: reply.status,
                    retry_after: None,
                };
                if let Some(again) = verdict.settled(crate::openai::transport::Cause::Unknown) {
                    refused.message.fields.insert("retryable".into(), json!(again));
                }
                return refused;
            }
            let bytes = if replay {
                match complete(self.protocol, &reply.bytes) {
                    Ok(b) => b,
                    Err(e) => return fail(e),
                }
            } else {
                reply.bytes
            };
            let mut provisional = String::new();
            let response = decode(
                self.protocol,
                self.profile.id,
                &self.model,
                [bytes.as_slice()],
                abort,
                &mut |s| provisional.push_str(s),
            );
            if abort.load(Ordering::SeqCst) {
                return fail("Cancelled");
            }
            if let Some(secret) = self.auth.secret() {
                let key = secret.expose();
                if provisional.contains(key) || contains(&response.message.fields["content"], key) {
                    return fail("Provider response withheld");
                }
            }
            if !replay
                && provisional.is_empty()
                && response.events == ["start", "error"]
                && let Some(message) = response
                    .message
                    .fields
                    .get("error_message")
                    .and_then(Value::as_str)
                && let Some(next) = recover(self.protocol, &body, 200, message, false)
            {
                body = next;
                replay = true;
                continue;
            }
            if !provisional.is_empty() {
                emit(&provisional);
            }
            if abort.load(Ordering::SeqCst) {
                return fail("Cancelled");
            }
            return response;
        }
    }
}
fn contains(v: &Value, secret: &str) -> bool {
    match v {
        Value::String(s) => s.contains(secret),
        Value::Array(items) => items.iter().any(|x| contains(x, secret)),
        Value::Object(fields) => fields
            .iter()
            .any(|(name, x)| name.contains(secret) || contains(x, secret)),
        _ => false,
    }
}
fn complete(p: Protocol, bytes: &[u8]) -> Checked<Vec<u8>> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
    if !v.is_object() || !v["error"].is_null() {
        return Err(INVALID);
    }
    let mut out = Vec::new();
    let mut push = |value: &Value| -> Checked<()> {
        out.extend_from_slice(b"data: ");
        serde_json::to_writer(&mut out, value).map_err(|_| INVALID)?;
        out.extend_from_slice(b"\n\n");
        if out.len() > MAX {
            return Err("Response too large");
        }
        Ok(())
    };
    match p {
        Protocol::Chat => push(&v)?,
        Protocol::Anthropic => {
            push(&json!({"type":"message_start","message":{"usage":v["usage"]}}))?;
            for (index, b) in v["content"].as_array().ok_or(INVALID)?.iter().enumerate() {
                push(&json!({"type":"content_block_start","index":index,"content_block":b}))?;
                push(&json!({"type":"content_block_stop","index":index}))?;
            }
            push(
                &json!({"type":"message_delta","delta":{"stop_reason":v["stop_reason"]},"usage":v["usage"]}),
            )?;
            push(&json!({"type":"message_stop"}))?;
        }
        _ => return Err(INVALID),
    }
    Ok(out)
}
