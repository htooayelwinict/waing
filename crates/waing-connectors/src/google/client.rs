//! Desktop application configuration. Only the trusted embedding reads or
//! writes a file. No endpoint, access grant or callback is imported.
use serde_json::{Value,json};
use std::io::Write;

#[cfg(test)]
mod tests;

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum ClientError {
    TooLarge, NotJson, NotClient, ServiceAccount, SavedSignIn, WebClient,
    MissingSecret, Damaged, WriteFailed,
}

/// Deliberately lacks Debug and Serialize. Export requires a private writer.
pub struct DesktopClient {
    id:String,
    secret:String,
    project:Option<String>,
}

fn field(v:&Value,max:usize)->Result<String,ClientError> {
    let text=v.as_str().map(str::trim).ok_or(ClientError::Damaged)?;
    if text.is_empty() || text.encode_utf16().count()>max || text.chars().any(char::is_control) {
        return Err(ClientError::Damaged);
    }
    Ok(text.to_owned())
}

impl DesktopClient {
    pub fn import(bytes:&[u8])->Result<Self,ClientError> {
        if bytes.len()>64*1024 { return Err(ClientError::TooLarge); }
        let v:Value=serde_json::from_slice(bytes).map_err(|_|ClientError::NotJson)?;
        if v["type"]=="service_account" {return Err(ClientError::ServiceAccount);}
        if v["type"]=="authorized_user" || v.get("refresh_token").is_some() || v.get("access_token").is_some() {
            return Err(ClientError::SavedSignIn);
        }
        if v.get("web").is_some() {return Err(ClientError::WebClient);}
        let installed=v.get("installed").filter(|i|i.is_object()).ok_or(ClientError::NotClient)?;
        let id=field(&installed["client_id"],512)?;
        if !id.strip_suffix(".apps.googleusercontent.com").is_some_and(|s|!s.is_empty() &&
            s.bytes().all(|b|b.is_ascii_alphanumeric() || b"._-".contains(&b))) {
            return Err(ClientError::Damaged);
        }
        if installed["client_secret"].as_str().is_none_or(|s|s.trim().is_empty()) {
            return Err(ClientError::MissingSecret);
        }
        let secret=field(&installed["client_secret"],512)?;
        let project=installed.get("project_id").map(|p|field(p,256)).transpose()?;
        Ok(Self {id,secret,project})
    }
    pub fn id(&self)->&str {&self.id}
    pub fn project(&self)->Option<&str> {self.project.as_deref()}

    /// The caller supplies the approved local destination and handles
    /// atomic publication. Never use an IPC or diagnostic stream.
    pub fn export(&self, mut writer:impl Write)->Result<(),ClientError> {
        let mut body=json!({"installed":{
            "client_id":self.id,"client_secret":self.secret,
            "auth_uri":"https://accounts.google.com/o/oauth2/auth",
            "token_uri":"https://oauth2.googleapis.com/token","redirect_uris":["http://localhost"]
        }});
        if let Some(project)=&self.project {body["installed"]["project_id"]=json!(project);}
        serde_json::to_writer_pretty(&mut writer,&body).map_err(|_|ClientError::WriteFailed)?;
        writer.write_all(b"\n").map_err(|_|ClientError::WriteFailed)
    }
}

impl DesktopClient {
    /// Consume a callback once. The trusted embedding must send the form
    /// directly to Google's token endpoint without redirects or logging.
    pub fn exchange_once<T>(&self, exchange: super::consent::Exchange,
        post: impl FnOnce(&str) -> super::Result<T>) -> super::Result<T> {
        use super::encode;
        let (code, verifier, redirect) = exchange.parameters();
        post(&format!("grant_type=authorization_code&client_id={}&client_secret={}&code={}&redirect_uri={}&code_verifier={}",
            encode(&self.id), encode(&self.secret), encode(code), encode(redirect), encode(verifier)))
    }
}

impl DesktopClient {
    /// Only pass the form to the fixed Google token endpoint.
    pub fn refresh_inbox<T>(&self, refresh: &str, post: impl FnOnce(&str) -> T) -> T {
        use super::encode;
        post(&format!("grant_type=refresh_token&client_id={}&client_secret={}&refresh_token={}",
            encode(&self.id), encode(&self.secret), encode(refresh)))
    }
}
