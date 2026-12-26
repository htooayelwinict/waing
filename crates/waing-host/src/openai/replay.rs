//! Synthetic, loopback-only protocol transport shared by the CLI and runner.
use super::*;
use providers::{
    Decoder, Protocol,
    prepare::{Target, prepare_for},
};
use crate::models::{
    catalog,
    providers::{normalize, providers},
};

#[derive(Clone)]
pub(super) struct Profile {
    provider: &'static str,
    model: String,
    protocol: Protocol,
    pub(super) tools: Vec<Value>,
}
impl Profile {
    fn path(&self) -> String {
        waing_ai::client::loopback_path(self.protocol.into(), &self.model)
    }
}

/// Keeps the first decoding failure. curl reports a refused chunk only as an
/// interrupted transfer, which would otherwise hide the cause.
pub(super) struct Replay {
    protocol: Protocol,
    decoder: Decoder,
    failure: Option<&'static str>,
}
impl Replay {
    pub(super) fn push(
        &mut self,
        bytes: &[u8],
        provider: &OpenAi,
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> bool {
        let mut deliver = |text: &str| {
            if abort.load(Ordering::SeqCst) {
                return;
            }
            emit(text);
            if let Some(observer) = &provider.observer
                && !abort.load(Ordering::SeqCst)
            {
                observer(text)
            }
        };
        let outcome = self.decoder.push(self.protocol, bytes, abort, &mut deliver);
        self.failure = self.failure.or(outcome.err());
        self.failure.is_none()
    }
}

impl OpenAi {
    pub(crate) fn summary_model(&self) -> models::Model {
        match &self.profile {
            Some(profile) => super::summary_model(profile.provider, &profile.model),
            None => super::summary_model("openai", &self.model),
        }
    }

    /// Profile names and model IDs select only a protocol. The transport always
    /// connects to the literal loopback address with a fixed dummy credential.
    pub fn profile_loopback(provider: &str, model: &str, port: u16) -> Result<Self, Error> {
        let id = normalize(provider);
        let profile = providers()
            .iter()
            .find(|p| p.id == id)
            .ok_or(Error::Unsupported)?;
        if model.is_empty()
            || model.len() > 192
            || !model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"@.-_:/".contains(&c))
            || model.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(Error::Invalid);
        }
        let entry = catalog()
            .into_iter()
            .find(|m| m.provider == id && m.id == model);
        let api = entry
            .as_ref()
            .and_then(|m| m.extra.get("api")?.as_str())
            .unwrap_or(profile.api);
        let protocol = Protocol::new(api)?;
        let mut client = Self::loopback("fixture", port)?;
        // new() rejects this marker, so it can never name a live request.
        client.model = format!("@{id}/{model}");
        client.profile = Some(Profile {
            provider: profile.id,
            model: model.into(),
            protocol,
            tools: vec![],
        });
        Ok(client)
    }
    /// Only the local driver has tools. Runner bootstrap does not forward grants.
    pub fn local_schema(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        self.profile.as_mut().ok_or(Error::Invalid)?.tools = tools;
        Ok(self)
    }
    pub(super) fn replay(
        &self,
        profile: &Profile,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Result<(Response, runtime::Measurements), Failure> {
        let port = self.port.ok_or("Missing loopback port")?;
        let url = format!("http://127.0.0.1:{port}{}", profile.path());
        let target = Target::new(profile.protocol, profile.provider, &profile.model);
        let body = prepare_for(&target, history, &profile.tools)
            .map_err(|_| "Invalid provider request")?;
        let mut replay = Replay {
            protocol: profile.protocol,
            decoder: Decoder::default(),
            failure: None,
        };
        let (verdict, said, cause) = transport::post_told(
            &self.request(url),
            transport::Acceptance::for_protocol(profile.protocol),
            &body.to_string(),
            abort,
            &mut |bytes| replay.push(bytes, self, abort, emit),
        );
        match verdict {
            Verdict::Answered => {}
            // The decoder stopped reading an accepted answer, and says why.
            Verdict::Stopped if replay.failure.is_some() => {}
            Verdict::Refused { status, .. } => {
                return Err(Failure {
                    error: transport::refusal_text(
                        profile.protocol.named(),
                        status,
                        &said,
                        &self.bearer,
                    ),
                    settled: verdict.settled(cause),
                });
            }
            _ => {
                return Err(Failure::transfer(
                    verdict,
                    cause,
                    "Provider transfer interrupted",
                ));
            }
        }
        let outcome = replay.decoder.finish_outcome(
            profile.protocol,
            profile.provider,
            &profile.model,
            abort,
            replay.failure,
        );
        Ok((outcome.response, outcome.measured))
    }
}
