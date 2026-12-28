//! Caller-owned Google consent. No browser launch, credential storage, HTTP
//! listener or token exchange is implicit in constructing a prompt.
use super::{Error, Result, encode, services};
use sha2::{Digest,Sha256};
use std::time::{Duration, Instant};

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
pub enum State { Waiting, Exchanging, Connected, Cancelled, Expired, Failed }

pub struct Prompt {
    pub flow_id: String,
    pub authorize_url: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub ttl: Duration,
}

/// Pass directly to the private token exchange. Neither secret is serializable
/// or printable through Debug. A callback can only produce this value once.
pub struct Exchange {
    code: String,
    verifier: String,
    redirect: String,
}

impl Exchange {
    pub fn parameters(&self) -> (&str,&str,&str) { (&self.code,&self.verifier,&self.redirect) }
}

pub struct Flow {
    id: String,
    expected: String,
    verifier: Option<String>,
    redirect: String,
    account: Option<String>,
    required_scopes: Option<Vec<String>>,
    deadline: Instant,
    state: State,
    revision: u64,
}

fn random() -> Result<String> {
    let mut bytes=[0u8;32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
    Ok(base64url(&bytes))
}

fn base64url(data:&[u8]) -> String {
    const ALPHABET:&[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out=String::new();
    let (mut carry,mut n)=(0u16,0);
    for &b in data {
        carry=(carry<<8)|u16::from(b);
        n+=8;
        while n>=6 {
            n-=6;
            out.push(ALPHABET[((carry>>n)&63) as usize] as char);
        }
    }
    if n>0 { out.push(ALPHABET[((carry<<(6-n))&63) as usize] as char); }
    out
}

fn component(raw:&str) -> Result<String> {
    let mut bytes=raw.bytes();
    let mut out=Vec::new();
    let hex=|v:Option<u8>| v.and_then(|b| (b as char).to_digit(16)).ok_or(Error::Invalid);
    while let Some(b)=bytes.next() {
        out.push(match b {
            b'+' => b' ',
            b'%' => (hex(bytes.next())?*16+hex(bytes.next())?) as u8,
            _ => b,
        });
    }
    let s=String::from_utf8(out).map_err(|_| Error::Invalid)?;
    if s.chars().any(char::is_control) { return Err(Error::Invalid); }
    Ok(s)
}

#[cfg(test)]
mod tests;

/// Scopes for the supported isolated Workspace operations. Gmail reply drafts
/// need the original message. Compose also permits delivery, so the caller
/// must independently restrict operations and HTTP routes to draft creation.
pub fn action_scopes(actions: &[&str]) -> Result<Vec<String>> {
    if actions.is_empty() { return Err(Error::Invalid); }
    let mut scopes = vec![String::from("openid"), String::from("email")];
    for action in actions {
        let required: &[&str] = match *action {
            "google.gmail.search" | "google.gmail.watch" => &["gmail.readonly"],
            "google.gmail.draft" => &["gmail.readonly", "gmail.compose"],
            "google.calendar.suggestTime" => &["calendar.calendarlist.readonly", "calendar.events.freebusy"],
            "google.drive.search" | "google.drive.read" => &["drive.readonly"],
            _ => return Err(Error::Invalid),
        };
        for name in required {
            let scope = format!("https://www.googleapis.com/auth/{name}");
            if !scopes.contains(&scope) { scopes.push(scope); }
        }
    }
    Ok(scopes)
}

fn exact_grant(required: &[String], granted: &[String]) -> bool {
    required.len() == granted.len() && required.iter().all(|scope| {
        granted.iter().any(|value| value == scope ||
            (scope == "email" && value == "https://www.googleapis.com/auth/userinfo.email"))
    })
}

/// Check only the exchanged scopes. Identity, tenant and per-call approval
/// remain the responsibility of the trusted embedding.
pub fn actions_ready(actions: &[&str], granted: &[String]) -> bool {
    action_scopes(actions).is_ok_and(|required| exact_grant(&required, granted))
}

impl Flow {
    pub fn start(client:&str,port:u16,account:Option<&str>,prior:&[String],choices:&[&str])
        -> Result<(Self,Prompt)> {
        let choices = if choices.is_empty() && prior.is_empty() { &services::CHOICES[..] } else { choices };
        let scopes=services::requested_scopes(prior,choices).ok_or(Error::Invalid)?;
        Self::begin(client, port, account, scopes, false, true)
    }

    /// Online consent for one known account, without inheriting prior grants.
    /// Only publish_for_actions may complete this flow.
    pub fn start_for_actions(client: &str, port: u16, account: &str, actions: &[&str])
        -> Result<(Self, Prompt)> {
        Self::begin(client, port, Some(account), action_scopes(actions)?, true, false)
    }

    pub fn remember_inbox(client: &str, port: u16, account: &str) -> Result<(Self, Prompt)> {
        Self::begin(client, port, Some(account), action_scopes(&[super::account::WATCH])?, true, true)
    }

    fn begin(client: &str, port: u16, account: Option<&str>, scopes: Vec<String>, isolated: bool, offline: bool)
        -> Result<(Self, Prompt)> {
        if port<1024 || client.len()>512 || !client.ends_with(".apps.googleusercontent.com")
            || !client.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || account.is_some_and(|s| s.len()>320 || !s.contains('@') ||
                s.chars().any(|c| c.is_whitespace() || c.is_control())) {
            return Err(Error::Invalid);
        }
        let redirect=format!("http://127.0.0.1:{port}/google/callback");
        let verifier=random()?;
        let challenge=base64url(&Sha256::digest(verifier.as_bytes()));
        let expected=random()?;
        let id=random()?;
        let ttl=Duration::from_secs(300);
        let access = if isolated && offline { "offline&include_granted_scopes=false" }
            else if isolated { "online&include_granted_scopes=false" }
            else { "offline&include_granted_scopes=true" };
        let required_scopes = isolated.then(|| scopes.clone());
        let mut url=format!("https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type={access}&code_challenge={challenge}&code_challenge_method=S256&state={expected}&prompt=select_account+consent",
            encode(client),encode(&redirect),encode(&scopes.join(" ")));
        if let Some(email)=account { url.push_str(&format!("&login_hint={}",encode(email))); }
        let prompt=Prompt { flow_id:id.clone(),authorize_url:url,redirect_uri:redirect.clone(),scopes,ttl };
        Ok((Self { id,expected,required_scopes,verifier:Some(verifier),redirect,account:account.map(str::to_lowercase),
            deadline:Instant::now()+ttl,state:State::Waiting,revision:1 },prompt))
    }

    fn change(&mut self,state:State) {
        self.verifier=None;
        self.expected.clear();
        self.state=state;
        self.revision+=1;
    }

    pub fn status(&mut self,id:&str) -> Result<(u64,State)> {
        if id!=self.id { return Err(Error::Missing); }
        if matches!(self.state,State::Waiting|State::Exchanging) && Instant::now()>=self.deadline {
            self.change(State::Expired);
        }
        Ok((self.revision,self.state))
    }

    pub fn cancel(&mut self,id:&str) -> Result<()> {
        if matches!(self.status(id)?.1,State::Waiting|State::Exchanging) { self.change(State::Cancelled); }
        Ok(())
    }

    pub fn callback(&mut self,id:&str,address:&str) -> Result<Exchange> {
        if self.status(id)?.1!=State::Waiting { return Err(Error::Denied); }
        if address.len()>8192 || address.contains('#') { return Err(Error::Invalid); }
        let (base,query)=address.trim().split_once('?').ok_or(Error::Invalid)?;
        if base!=self.redirect { return Err(Error::Denied); }
        let mut params=std::collections::HashMap::new();
        for pair in query.split('&') {
            let (name,value)=pair.split_once('=').ok_or(Error::Invalid)?;
            if params.insert(component(name)?,component(value)?).is_some() { return Err(Error::Invalid); }
        }
        if params.get("state")!=Some(&self.expected) { return Err(Error::Denied); }
        if params.contains_key("error") {
            self.change(State::Failed);
            return Err(Error::Denied);
        }
        let code=params.remove("code").filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or(Error::Invalid)?;
        let verifier=self.verifier.take().ok_or(Error::Denied)?;
        self.change(State::Exchanging);
        Ok(Exchange { code,verifier,redirect:self.redirect.clone() })
    }

    /// The trusted exchanger supplies the verified identity. The caller must
    /// serialize this decision and publication of the grant with revocation.
    pub fn finish(&mut self,id:&str,verified:Option<&str>) -> Result<()> {
        self.publish(id,verified,|| Ok(()))
    }

    /// Mark the flow connected only after the host durably publishes the grant.
    pub fn publish<T>(&mut self,id:&str,verified:Option<&str>,commit:impl FnOnce()->Result<T>) -> Result<T> {
        self.complete(id, verified, None, commit)
    }

    /// Supply the actual scopes reported by the trusted exchanger. Reject both
    /// partial grants and unexpected additional privileges before committing.
    pub fn publish_for_actions<T>(&mut self, id: &str, verified: Option<&str>,
        granted: &[String], commit: impl FnOnce() -> Result<T>) -> Result<T> {
        self.complete(id, verified, Some(granted), commit)
    }

    fn complete<T>(&mut self, id: &str, verified: Option<&str>, granted: Option<&[String]>,
        commit: impl FnOnce() -> Result<T>) -> Result<T> {
        if self.status(id)?.1!=State::Exchanging { return Err(Error::Denied); }
        match (&self.required_scopes, granted) {
            (None, None) => (),
            (Some(required), Some(actual)) if exact_grant(required, actual) => (),
            _ => {
                self.change(State::Failed);
                return Err(Error::Denied);
            }
        }
        if !verified.is_some_and(|email| email.contains('@') &&
            self.account.as_ref().is_none_or(|wanted| wanted.eq_ignore_ascii_case(email))) {
            self.change(State::Failed);
            return Err(Error::Denied);
        }
        let result=commit();
        self.change(if result.is_ok() { State::Connected } else { State::Failed });
        result
    }
}

#[test]
fn remembered_inbox_is_isolated_and_explicit() {
    let client="fixture.apps.googleusercontent.com";
    let (_,prompt)=Flow::remember_inbox(client,41111,"one@example.org").unwrap();
    assert!(prompt.authorize_url.contains("access_type=offline&include_granted_scopes=false"));
    let (_,online)=Flow::start_for_actions(client,41111,"one@example.org",&[super::account::WATCH]).unwrap();
    assert!(online.authorize_url.contains("access_type=online"));
    assert_eq!(prompt.scopes,online.scopes);
}
