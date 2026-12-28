//! Private, account-bound Google HTTPS. Origin selection and authentication
//! stay here. Provider response bodies are never copied into errors.
use super::{Origin, Value};
use crate::rest::workspace_exchange;

#[derive(Clone, Copy)]
pub enum Failure { Missing, Denied, Unavailable, TooLarge }

type Result<T> = std::result::Result<T,Failure>;

pub struct WorkspaceSession {
    authorization: String,
    subject:Option<String>,
    lifetime:u64,
    #[cfg(feature="loopback-fixtures")]
    fixture:Option<u16>,
}

impl WorkspaceSession {
    pub fn open(account: &str, token: &str) -> Result<Self> {
        Self::verified(account, token, Identity::Account)
    }

    fn verified(account:&str, token:&str, identity:Identity<'_>) -> Result<Self> {
        if account.is_empty() || token.is_empty() || token.len()>16300 ||
            !token.bytes().all(|b| b.is_ascii_graphic()) { return Err(Failure::Denied); }
        let mut session = Self { authorization: format!("Bearer {token}"),subject:None,lifetime:0,#[cfg(feature="loopback-fixtures")] fixture:None };
        let bytes = session.exchange("identity","GET","/v1/userinfo",None,"application/json",None,false)?;
        let user: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::Denied)?;
        if !matches_identity(&user, account, identity) {
            return Err(Failure::Denied);
        }
        session.subject=user["sub"].as_str().map(String::from);
        Ok(session)
    }

    fn exchange(&self, service:&str, method:&str, path:&str, body:Option<&[u8]>,
        content_type:&str, key:Option<&str>, media:bool) -> Result<Vec<u8>> {
        #[cfg(feature="loopback-fixtures")]
        if let Some(port)=self.fixture{
            if service!="gmail" || method!="GET" || !path.starts_with("/gmail/v1/users/me/threads?"){return Err(Failure::Denied)}
            let (code,bytes)=workspace_exchange(&Origin::Loopback(port),path,"Bearer fixture","GET",None,
                "application/json",None,false).map_err(|_|Failure::Unavailable)?;
            return if code==200{Ok(bytes)}else{Err(Failure::Denied)}
        }
        let host = match service {
            "identity" if path=="/v1/userinfo" && method=="GET" => "openidconnect.googleapis.com",
            "gmail" if path.starts_with("/gmail/v1/users/me/") => "gmail.googleapis.com",
            "calendar" if path.starts_with("/calendar/v3/") => "www.googleapis.com",
            "contacts" if path.starts_with("/v1/") => "people.googleapis.com",
            "sheets" if path.starts_with("/v4/spreadsheets") => "sheets.googleapis.com",
            "docs" if path.starts_with("/v1/documents") => "docs.googleapis.com",
            "drive" if path.starts_with("/drive/v3/") || path.starts_with("/upload/drive/v3/") => "www.googleapis.com",
            _ => return Err(Failure::Denied),
        };
        let route = path.split('?').next().unwrap_or_default().to_ascii_lowercase().replace("%2e",".");
        if route.split('/').any(|s| matches!(s,"."|"..")) || path.contains(['#','\\']) ||
            (key.is_some() && service!="drive") { return Err(Failure::Denied); }
        let (status,data) = workspace_exchange(&Origin::Provider(host),path,&self.authorization,
            method,body,content_type,key,media).map_err(|_| Failure::Unavailable)?;
        match status {
            200..=299 if media && data.len()>2_900_000 => Err(Failure::TooLarge),
            200..=299 => Ok(data),
            401 | 403 => Err(Failure::Denied),
            404 => Err(Failure::Missing),
            _ => Err(Failure::Unavailable),
        }
    }

    pub fn request(&self,service:&str,method:&str,path:&str,body:Option<&Value>,key:Option<&str>) -> Result<Value> {
        let payload = body.map(Value::to_string);
        let bytes = self.exchange(service,method,path,payload.as_deref().map(str::as_bytes),"application/json",key,false)?;
        if bytes.is_empty() { return Ok(Value::Null); }
        serde_json::from_slice(&bytes).map_err(|_| Failure::Unavailable)
    }

    pub fn download(&self,service:&str,path:&str,key:Option<&str>) -> Result<Vec<u8>> {
        self.exchange(service,"GET",path,None,"application/json",key,true)
    }

    pub fn upload(&self,path:&str,metadata:&Value,bytes:&[u8],mime:&str,boundary:&str) -> Result<Value> {
        if bytes.len()>2_900_000 { return Err(Failure::TooLarge); }
        if mime.is_empty() || mime.len()>200 || !mime.bytes().all(|b| b.is_ascii_alphanumeric() ||
            b"/.+-_".contains(&b)) || boundary.len()!=32 || !boundary.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Failure::Denied);
        }
        let mut data = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: {mime}\r\n\r\n").into_bytes();
        data.extend_from_slice(bytes);
        data.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let content_type = format!("multipart/related; boundary={boundary}");
        let reply = self.exchange("drive","POST",path,Some(&data),&content_type,None,false)?;
        serde_json::from_slice(&reply).map_err(|_| Failure::Unavailable)
    }
}

impl WorkspaceSession {
    #[cfg(feature="loopback-fixtures")]
    pub fn fixture(port:u16)->Self{
        Self{authorization:String::new(),subject:None,lifetime:0,fixture:Some(port)}
    }

    pub fn mail_source(&self,account:&str,since:i64,senders:&[&str]) -> Option<super::Google> {
        #[cfg(feature="loopback-fixtures")]
        if let Some(port)=self.fixture{
            return super::Google::gmail(account,"fixture",Origin::Loopback(port),since,senders)
        }
        super::Google::gmail(account,self.authorization.strip_prefix("Bearer ")?,
            super::GMAIL,since,senders)
    }

    pub fn calendar_source(&self,account:&str,calendar:&str,minutes:u16,organizers:&[&str]) -> Option<super::Google> {
        super::Google::calendar(account,self.authorization.strip_prefix("Bearer ")?,
            super::CALENDAR,calendar,minutes,organizers)
    }
}

impl WorkspaceSession {
    /// Probe fixed, read-only resources. Successful payloads may contain
    /// private account data and are discarded before leaving transport.
    pub fn readiness_probe(&self, service: &str) -> Result<(u16, Value)> {
        let (origin, path) = match service {
            "gmail" => ("gmail.googleapis.com", "/gmail/v1/users/me/profile"),
            "calendar" => ("www.googleapis.com", "/calendar/v3/users/me/calendarList?maxResults=1"),
            "drive" => ("www.googleapis.com", "/drive/v3/about?fields=user"),
            "docs" => ("docs.googleapis.com", "/v1/documents/waing-readiness-check"),
            "sheets" => ("sheets.googleapis.com", "/v4/spreadsheets/waing-readiness-check"),
            "contacts" => ("people.googleapis.com", "/v1/people/me/connections?pageSize=1&personFields=names"),
            _ => return Err(Failure::Denied),
        };
        let (status, bytes) = workspace_exchange(&Origin::Provider(origin), path,
            &self.authorization, "GET", None, "application/json", None, false)
            .map_err(|_| Failure::Unavailable)?;
        let mut error = Value::Null;
        if status >= 400 && bytes.len() <= 65536 {
            if let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) {
                error = body.get_mut("error").map(Value::take).unwrap_or(Value::Null);
            }
        }
        Ok((status, serde_json::json!({"error":error})))
    }
}

#[test]
fn restricted_workspace_personal_identity_requires_verified_unhosted_gmail() {
    let valid = serde_json::json!({"email":"fixture@gmail.com","email_verified":true,"sub":"123"});
    let approved = |user:&Value| matches_identity(user,"fixture@gmail.com",Identity::Personal);
    assert!(approved(&valid));
    for (key, value) in [
        ("email",Value::from("different@gmail.com")),
        ("email_verified",Value::from(false)),
        ("sub",Value::from(" ")),
        ("hd",Value::from("gmail.com")),
        ("hd",Value::Null),
    ] {
        let mut bad = valid.clone();
        bad[key] = value;
        assert!(!approved(&bad));
    }
    for address in ["fixture@lab.invalid","a@b@gmail.com","@gmail.com","a b@gmail.com"] {
        let mut bad = valid.clone();
        bad["email"] = address.into();
        assert!(!matches_identity(&bad,address,Identity::Personal));
    }
}

#[test]
fn restricted_workspace_requires_verified_hosted_identity() {
    let valid = serde_json::json!({"email":"a@lab.invalid","email_verified":true,"hd":"lab.invalid","sub":"123"});
    let approved = |user:&Value| matches_identity(user,"a@lab.invalid",Identity::Hosted("lab.invalid"));
    assert!(approved(&valid));
    for key in ["email","email_verified","hd","sub"] {
        let mut missing = valid.clone();
        missing[key] = Value::Null;
        assert!(!approved(&missing));
    }
    let mut other = valid;
    other["hd"] = Value::from("other.invalid");
    assert!(!approved(&other));
}

enum Identity<'a> {
    Account,
    Hosted(&'a str),
    Personal,
}

/// Require the primary Gmail address. Do not normalize aliases or dot variants.
pub fn personal_gmail_address(account: &str) -> bool {
    account.split_once('@').is_some_and(|(name, domain)| {
        domain.eq_ignore_ascii_case("gmail.com") && name.len() <= 64 &&
            name.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
    })
}

fn matches_identity(user:&Value, account:&str, identity:Identity<'_>) -> bool {
    user["email_verified"] == true &&
        user["email"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(account)) &&
        match identity {
            Identity::Account => true,
            Identity::Hosted(expected) => !expected.is_empty() &&
            user["hd"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(expected)) &&
            user["sub"].as_str().is_some_and(|s| !s.trim().is_empty()),
            Identity::Personal => personal_gmail_address(account) && user.get("hd").is_none() &&
                user["sub"].as_str().is_some_and(|s| !s.trim().is_empty()),
        }
}

impl WorkspaceSession {
    /// Private desktop exchange. No redirect, credential persistence or refresh.
    /// The embedding must verify exact scopes before publishing any capability.
    pub fn exchange_desktop(form:&str, account:&str, hosted_domain:&str) -> Result<(Self, Vec<String>)> {
        if hosted_domain.is_empty() { return Err(Failure::Denied); }
        Self::exchange_for_identity(form, account, Identity::Hosted(hosted_domain))
    }

    /// Explicit consumer consent only. The caller must verify scopes before use.
    pub fn exchange_personal_desktop(form:&str, account:&str) -> Result<(Self, Vec<String>)> {
        if !personal_gmail_address(account) { return Err(Failure::Denied); }
        Self::exchange_for_identity(form, account, Identity::Personal)
    }

    /// Verified identity and bounded lifetime for an isolated, online-only session.
    pub fn exchange_inbox(form:&str,account:&str)->Result<(Self,Vec<String>,String,u64)> {
        let (session,scopes)=Self::exchange_for_identity(form,account,Identity::Account)?;
        let subject=session.subject.clone().ok_or(Failure::Denied)?;
        let ttl=session.lifetime.min(3600);
        Ok((session,scopes,subject,ttl))
    }

    fn exchange_for_identity(form:&str, account:&str, identity:Identity<'_>) -> Result<(Self, Vec<String>)> {
        if form.len() > 65536 || !form.starts_with("grant_type=authorization_code&") {
            return Err(Failure::Denied);
        }
        let (status, bytes) = workspace_exchange(&Origin::Provider("oauth2.googleapis.com"),
            "/token", "", "POST", Some(form.as_bytes()), "application/x-www-form-urlencoded", None, false)
            .map_err(|_| Failure::Unavailable)?;
        if status != 200 || bytes.len() > 65536 { return Err(Failure::Denied); }
        let reply: Value = serde_json::from_slice(&bytes).map_err(|_| Failure::Denied)?;
        let (token, scopes) = online_grant(&reply)?;
        let mut session = Self::verified(account, token, identity)?;
        session.lifetime=reply["expires_in"].as_u64().unwrap_or(0);
        Ok((session, scopes))
    }
}

fn online_grant(reply:&Value) -> Result<(&str,Vec<String>)> {
    if reply.get("error").is_some() || reply.get("refresh_token").is_some() ||
        !reply["token_type"].as_str().is_some_and(|v| v.eq_ignore_ascii_case("Bearer")) ||
        reply["expires_in"].as_u64().unwrap_or(0)==0 { return Err(Failure::Denied); }
    let token = reply["access_token"].as_str().ok_or(Failure::Denied)?;
    let scopes = reply["scope"].as_str().ok_or(Failure::Denied)?;
    if token.is_empty() || scopes.is_empty() || !scopes.bytes().all(|b| b.is_ascii_graphic() || b==b' ') {
        return Err(Failure::Denied);
    }
    Ok((token, scopes.split_ascii_whitespace().map(str::to_owned).collect()))
}

#[test]
fn restricted_workspace_accepts_only_online_token_response() {
    let valid = serde_json::json!({"token_type":"Bearer","access_token":"fixture","expires_in":3600,"scope":"openid email"});
    assert!(online_grant(&valid).is_ok());
    for key in ["scope","token_type","access_token","expires_in","refresh_token","error"] {
        let mut bad = valid.clone();
        bad[key] = Value::Null;
        assert!(online_grant(&bad).is_err());
    }
}

#[test]
fn renewable_grant_requires_initial_secret_and_accepts_rotation_only_when_valid() {
    let mut reply = serde_json::json!({"token_type":"Bearer","access_token":"fixture","expires_in":3600,"scope":"openid email"});
    assert!(renewable_grant(reply.clone(), None).is_err());
    assert!(renewable_grant(reply.clone(), Some("prior")).is_ok_and(|(_,_,key,_)|key=="prior"));
    reply["refresh_token"]=serde_json::json!("replacement");
    assert!(online_grant(&reply).is_err());
    assert!(renewable_grant(reply.clone(), Some("prior")).is_ok_and(|(_,_,key,_)|key=="replacement"));
    reply["refresh_token"]=Value::Null;
    assert!(renewable_grant(reply, Some("prior")).is_err());
}

fn renewable_grant(mut reply:Value, prior:Option<&str>) -> Result<(String,Vec<String>,String,u64)> {
    let refresh=match reply.as_object_mut().ok_or(Failure::Denied)?.remove("refresh_token") {
        Some(Value::String(value))=>value,
        None=>prior.ok_or(Failure::Denied)?.to_owned(),
        _=>return Err(Failure::Denied),
    };
    if refresh.is_empty() || refresh.len()>4096 || !refresh.bytes().all(|b|b.is_ascii_graphic()) {
        return Err(Failure::Denied);
    }
    let (token,scopes)=online_grant(&reply)?;
    Ok((token.into(),scopes,refresh,reply["expires_in"].as_u64().unwrap_or(0).min(3600)))
}

impl WorkspaceSession {
    /// A distinct opt-in exchange. Every access token needs a fresh UserInfo check.
    pub fn remembered_inbox(form:&str,account:&str,prior:Option<&str>)
        -> Result<(Self,Vec<String>,String,u64,String)> {
        let prefix=if prior.is_some() {"grant_type=refresh_token&"} else {"grant_type=authorization_code&"};
        if !form.starts_with(prefix) || form.len()>65536 {return Err(Failure::Denied)}
        let (status,bytes)=workspace_exchange(&Origin::Provider("oauth2.googleapis.com"),
            "/token","","POST",Some(form.as_bytes()),"application/x-www-form-urlencoded",None,false)
            .map_err(|_|Failure::Unavailable)?;
        if status==429 || status>=500 || status==408 {return Err(Failure::Unavailable)}
        if bytes.len()>65536 {return Err(Failure::Denied)}
        let reply:Value=serde_json::from_slice(&bytes).map_err(|_|Failure::Denied)?;
        if matches!(reply["error"].as_str(),Some("temporarily_unavailable"|"server_error")){
            return Err(Failure::Unavailable)
        }
        if status!=200 {return Err(Failure::Denied)}
        let (token,scopes,refresh,ttl)=renewable_grant(reply,prior)?;
        let session=Self::verified(account,&token,Identity::Account)?;
        let subject=session.subject.clone().ok_or(Failure::Denied)?;
        Ok((session,scopes,subject,ttl,refresh))
    }
}
