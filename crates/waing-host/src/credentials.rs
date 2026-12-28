//! Provider credentials: selection, sign-in, refresh and private storage in
//! `~/.waing/agent/auth.json`, in the same format and under the same lock as
//! the Python reference. The caller supplies a trusted home, provider policy,
//! environment snapshot, clock and HTTP transport. No process environment or logging.
//!
//! The app needs two calls:
//! - [`Store::sign_in`] signs in with one [`SignIn`] method and saves the result.
//! - [`Store::credential`] returns the credential for one provider request and
//!   renews an expired sign-in once, under the file lock.
#![cfg(unix)]
mod callback;
mod codec;
mod flows;
mod net;
mod oauth;
pub use storage::agent_dir;
mod storage;
pub use flows::enterprise_host;
pub use net::{
    Clock, DeviceCode, Endpoints, Http, HttpRequest, HttpResponse, Method, Net, SignIn, SignInUi,
    SystemClock, TransportFailed,
};
use serde_json::{Value, json};
use std::path::Path;
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Malformed,
    Storage,
    CommitUncertain,
    Missing,
    Unsupported,
    Account,
    Scope,
    Expired,
    Refresh,
    /// The person declined the sign-in on the provider's page.
    Denied,
    /// The sign-in or device code expired before it was approved.
    TimedOut,
    Cancelled,
    /// The provider could not be reached.
    Transport,
    /// The provider refused the request.
    Rejected,
    /// The provider sent a response that cannot be used.
    Response,
    /// The returned sign-in does not belong to this attempt.
    State,
}
/// Plain messages for people. They never include a provider's reply or a secret.
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Error::Malformed => "The saved credentials or the value given are not valid.",
            Error::Storage => {
                "The credentials file could not be used safely. It must be a private file owned by you, not a link."
            }
            Error::CommitUncertain => {
                "The credentials were written, but the disk did not confirm the save."
            }
            Error::Missing => "No credential is set up for this provider.",
            Error::Unsupported => "This kind of credential is not supported for this provider.",
            Error::Account => "The saved sign-in belongs to a different account.",
            Error::Scope => "The saved sign-in does not allow this request.",
            Error::Expired => "The saved sign-in has expired and cannot be renewed offline.",
            Error::Refresh => {
                "The saved sign-in could not be renewed; sign in again. The saved credential was kept."
            }
            Error::Denied => "Sign-in was declined on the provider's page.",
            Error::TimedOut => "Sign-in was not completed in time.",
            Error::Cancelled => "Sign-in was cancelled.",
            Error::Transport => {
                "The provider could not be reached. The saved credential was kept; try again."
            }
            Error::Rejected => "The provider refused the sign-in request.",
            Error::Response => "The provider sent a response Waing cannot use.",
            Error::State => "The returned code does not belong to this sign-in attempt.",
        })
    }
}
impl std::error::Error for Error {}
pub struct Store<'a> {
    home: &'a Path,
    agent: Option<&'a Path>,
}
impl<'a> Store<'a> {
    pub fn new(home: &'a Path) -> Self {
        Self { home, agent: None }
    }
    /// The same agent directory used for settings, including an explicit
    /// WAING_CODING_AGENT_DIR. Never fall back to another profile.
    pub fn at_agent(home: &'a Path, agent: &'a Path) -> Self {
        Self {
            home,
            agent: Some(agent),
        }
    }
}
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Source {
    Runtime,
    Stored,
    Environment,
    OAuth,
    Ambient,
    Keyless,
}
pub struct Secret(String);
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}
#[derive(Debug)]
pub struct Resolved {
    source: Source,
    secret: Option<Secret>,
    offline: bool,
    oauth_provider: Option<String>,
    account_id: Option<Secret>,
    enterprise_domain: Option<Secret>,
}
impl Resolved {
    /// Transport binding of this snapshot. Only a verified OAuth record
    /// has a provider. Never use one provider's access token at another.
    pub fn oauth_provider(&self) -> Option<&str> {
        self.oauth_provider.as_deref()
    }
    pub fn offline(&self) -> bool {
        self.offline
    }
    /// The Codex account from the same locked record as the access token.
    pub fn account_id(&self) -> Option<&str> {
        // Python derives the header from the JWT (codex_auth.py:13–25).
        // A hand-edited account field cannot redirect a valid grant.
        let saved = self.account_id.as_ref()?.expose();
        let claimed = flows::codex_account(self.secret()?.expose()).ok()?;
        (claimed == saved).then_some(saved)
    }
    /// Normalized GitHub Enterprise domain, if this is a Copilot grant.
    pub fn enterprise_domain(&self) -> Option<&str> {
        self.enterprise_domain.as_ref().map(Secret::expose)
    }
    pub fn source(&self) -> Source {
        self.source
    }
    pub fn secret(&self) -> Option<&Secret> {
        self.secret.as_ref()
    }
}
#[derive(Default, Clone, Copy)]
pub struct Request<'a> {
    pub provider: &'a str,
    pub runtime: Option<&'a str>,
    pub env: &'a [(&'a str, &'a str)],
    pub key_names: &'a [&'a str],
    pub account: Option<&'a str>,
    pub scopes: &'a [&'a str],
    pub offline: bool,
    pub adc_exists: bool,
    pub keyless_endpoint: bool,
}
pub struct RefreshFailed;
fn validate(text: &str) -> Result<(), Error> {
    if text.is_empty() || text.chars().any(|c| c.is_control() || c.is_whitespace()) {
        Err(Error::Malformed)
    } else {
        Ok(())
    }
}
fn key(source: Source, text: &str, offline: bool) -> Result<Resolved, Error> {
    validate(text)?;
    Ok(Resolved {
        source,
        secret: Some(Secret(text.to_owned())),
        offline,
        oauth_provider: None,
        account_id: None,
        enterprise_domain: None,
    })
}
impl Store<'_> {
    /// Sign in to `method.provider()` and save the credential. The network part
    /// runs without the file lock; the save is one atomic transaction.
    pub fn sign_in(
        &self,
        method: SignIn<'_>,
        net: &Net<'_>,
        ui: &mut dyn SignInUi,
    ) -> Result<(), Error> {
        self.sign_in_grant(method, net, ui).map(drop)
    }
    /// Return the precise grant committed by this attempt. A later store read
    /// might observe another chat's login or logout. No secret is handed to
    /// the caller until persistence succeeds and the lock is released.
    pub fn sign_in_grant(
        &self,
        method: SignIn<'_>,
        net: &Net<'_>,
        ui: &mut dyn SignInUi,
    ) -> Result<Resolved, Error> {
        let provider = method.provider();
        let attempt = self.transaction(|data, lock| {
            Ok((storage::Attempt::begin(provider, data, lock)?, false))
        })?;
        let record = flows::sign_in(method, net, ui)?;
        // The same checks a renewal must pass before it may be saved.
        let grant =
            oauth::check_new(provider, &record, net.clock.now_ms()).map_err(|e| match e {
                Error::Expired => Error::Response,
                e => e,
            })?;
        self.transaction(|data, lock| {
            attempt.finish(data, lock, record)?;
            Ok((grant, true))
        })
    }
    /// The credential for one request. An expired sign-in is renewed once through
    /// `net`, under the provider file lock; a failed renewal keeps the saved one.
    pub fn credential(&self, req: Request<'_>, net: &Net<'_>) -> Result<Resolved, Error> {
        let cause = std::cell::Cell::new(None);
        let result = self.resolve(
            req,
            || net.clock.now_ms(),
            |record| {
                flows::refresh(req.provider, net, record).map_err(|e| {
                    cause.set(Some(e));
                    RefreshFailed
                })
            },
        );
        match (result, cause.take()) {
            (Err(Error::Refresh), Some(Error::Transport)) => Err(Error::Transport),
            (result, _) => result,
        }
    }
    pub fn set_key(&self, provider: &str, text: &str) -> Result<(), Error> {
        self.save_key(provider,text,None)
    }

    /// The gateway fields and key must be committed together. A cancelled
    /// prompt cannot leave a key attached to the previous account.
    pub fn set_cloudflare_key(&self,provider:&str,text:&str,account:&str,gateway:Option<&str>)->Result<(),Error>{
        let valid=|v:&str| (1..=256).contains(&v.len()) &&
            v.bytes().all(|c|c.is_ascii_alphanumeric() || b"_-".contains(&c));
        if !valid(account) {return Err(Error::Malformed);}
        let mut env=json!({"CLOUDFLARE_ACCOUNT_ID":account});
        match (provider,gateway){
            ("cloudflare-workers-ai",None)=>{},
            ("cloudflare-ai-gateway",Some(id)) if valid(id)=>env["CLOUDFLARE_GATEWAY_ID"]=json!(id),
            _=>return Err(Error::Malformed),
        }
        self.save_key(provider,text,Some(env))
    }

    fn save_key(&self,provider:&str,text:&str,environment:Option<Value>)->Result<(),Error>{
        validate(provider)?;
        validate(text)?;
        if provider == "openai-codex" {
            return Err(Error::Unsupported);
        }
        self.transaction(|data, lock| {
            storage::invalidate(lock, provider)?;
            let mut next = json!({"type":"api_key","key":text});
            if let Some(env)=environment {
                next["env"]=env;
            }else if let Some(record) = data.get(provider)
                && record["type"] == "api_key"
                && let Some(env) = record.get("env")
            {
                next["env"] = env.clone();
            }
            data.insert(provider.into(), next);
            Ok(((), true))
        })
    }
    /// List all non-empty Python records, independent of the providers this
    /// app can log in. IDs are lookup keys, never display text.
    pub fn saved_providers(&self) -> Result<Vec<String>, Error> {
        self.transaction(|data, _| {
            let saved = data
                .iter()
                .filter_map(|(id, record)| {
                    record
                        .as_object()
                        .is_some_and(|v| !v.is_empty())
                        .then(|| id.clone())
                })
                .collect();
            Ok((saved, false))
        })
    }
    /// A saved API key is never a candidate for subscription refresh.
    pub fn has_subscription(&self, provider: &str) -> Result<bool, Error> {
        self.transaction(|data, _| {
            Ok((
                data.get(provider).is_some_and(|r| r["type"] == "oauth"),
                false,
            ))
        })
    }
    /// Remove persisted credentials. Caller owns any explicit or environment overrides.
    pub fn logout(&self, provider: &str) -> Result<(), Error> {
        validate(provider)?;
        self.transaction(|data, lock| {
            storage::invalidate(lock, provider)?;
            Ok(((), data.shift_remove(provider).is_some()))
        })
    }
    /// The transport supplies only its injected OPENAI_API_KEY fallback.
    pub fn openai(&self, runtime: Option<&str>, env: Option<&str>) -> Result<Resolved, Error> {
        let vars = [("OPENAI_API_KEY", env.unwrap_or_default())];
        self.resolve(
            Request {
                provider: "openai",
                runtime,
                env: &vars,
                offline: true,
                ..Request::default()
            },
            || 0,
            |_| Err(RefreshFailed),
        )
    }
    /// The trusted refresh adapter runs under the provider file lock. It must not
    /// reenter this store or log the raw provider record. Return only normalized data.
    pub fn resolve(
        &self,
        req: Request<'_>,
        now_ms: impl Fn() -> u64,
        refresh: impl FnOnce(&Value) -> Result<Value, RefreshFailed>,
    ) -> Result<Resolved, Error> {
        validate(req.provider)?;
        if req.provider != "openai-codex"
            && let Some(text) = req.runtime
        {
            return req.api_key(Some((Source::Runtime, text)), None);
        }
        self.transaction(|data, _| {
            let record = data.get(req.provider);
            let stored = match record {
                Some(value) => match value["type"].as_str() {
                    Some("oauth")
                        if matches!(
                            req.provider,
                            "openai-codex" | "anthropic" | "github-copilot"
                        ) =>
                    {
                        let (result, next) = oauth::resolve(req, value, now_ms, refresh)?;
                        if let Some(next) = next {
                            data.insert(req.provider.into(), next);
                            return Ok((result, true));
                        }
                        return Ok((result, false));
                    }
                    Some("api_key") if req.provider != "openai-codex" => Some((
                        Source::Stored,
                        value["key"].as_str().ok_or(Error::Malformed)?,
                    )),
                    _ => return Err(Error::Unsupported),
                },
                None => None,
            };
            Ok((req.api_key(stored, record.map(|v| &v["env"]))?, false))
        })
    }
}
impl Request<'_> {
    fn env(&self, name: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| *v)
            .filter(|v| !v.trim().is_empty())
    }
    fn api_key(
        &self,
        selected: Option<(Source, &str)>,
        stored_env: Option<&Value>,
    ) -> Result<Resolved, Error> {
        if self.provider == "openai-codex" {
            return Err(Error::Missing);
        }
        if self.account.is_some() {
            return Err(Error::Account);
        }
        if !self.scopes.is_empty() {
            return Err(Error::Scope);
        }
        let names: &[&str] = match self.provider {
            "openai" => &["OPENAI_API_KEY"],
            "anthropic" => &["ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"],
            "github-copilot" => &["COPILOT_GITHUB_TOKEN"],
            "amazon-bedrock" => &[],
            "google-vertex" => &["GOOGLE_CLOUD_API_KEY"],
            "cloudflare-ai-gateway" | "cloudflare-workers-ai" => {
                let present = |k: &str| {
                    self.env(k).is_some()
                        || stored_env
                            .and_then(|v| v[k].as_str())
                            .is_some_and(|s| !s.trim().is_empty())
                };
                if !present("CLOUDFLARE_ACCOUNT_ID")
                    || (self.provider == "cloudflare-ai-gateway"
                        && !present("CLOUDFLARE_GATEWAY_ID"))
                {
                    return Err(Error::Missing);
                }
                &["CLOUDFLARE_API_KEY"]
            }
            _ => self.key_names,
        };
        if let Some((source, text)) = selected {
            return key(source, text, self.offline);
        }
        if let Some(text) = names.iter().find_map(|name| self.env(name)) {
            return key(Source::Environment, text, self.offline);
        }
        let has = |k: &str| self.env(k).is_some();
        let source = match self.provider {
            "amazon-bedrock"
                if [
                    "AWS_BEARER_TOKEN_BEDROCK",
                    "AWS_PROFILE",
                    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
                    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
                    "AWS_WEB_IDENTITY_TOKEN_FILE",
                ]
                .into_iter()
                .any(has)
                    || (has("AWS_ACCESS_KEY_ID") && has("AWS_SECRET_ACCESS_KEY")) =>
            {
                Source::Ambient
            }
            "google-vertex"
                if self.adc_exists
                    && (has("GOOGLE_CLOUD_PROJECT") || has("GCLOUD_PROJECT"))
                    && has("GOOGLE_CLOUD_LOCATION") =>
            {
                Source::Ambient
            }
            _ if self.keyless_endpoint && names.is_empty() && self.provider != "amazon-bedrock" => {
                Source::Keyless
            }
            _ => return Err(Error::Missing),
        };
        Ok(Resolved {
            source,
            secret: None,
            offline: self.offline,
            oauth_provider: None,
            account_id: None,
            enterprise_domain: None,
        })
    }
}
