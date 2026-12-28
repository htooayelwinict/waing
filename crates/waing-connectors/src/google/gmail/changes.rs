use super::*;
use std::collections::HashMap;

pub(in crate::google) fn write(api: &dyn Workspace, account: &str, action: &str, p: &Value) -> Result<Value> {
    match action {
        "google.gmail.draft" => message::draft(api,account,p),
        "google.gmail.send" => send(api,account,draft_id(p["ref"].as_str().ok_or(Error::Invalid)?)?),
        "google.gmail.modify" => modify(api,account,p),
        _ => Err(Error::Invalid),
    }
}

fn send(api: &dyn Workspace, account: &str, key: &str) -> Result<Value> {
    let draft = Mail(api).get(&format!("{ROOT}/drafts/{key}?format=metadata"))?;
    if draft["id"]!=key { return Err(Error::Malformed); }
    let m = &draft["message"];
    let to = addresses(header(m,"To")?)?;
    let cc = addresses(header(m,"Cc")?)?;
    let bcc = addresses(header(m,"Bcc")?)?;
    if to.is_empty() && cc.is_empty() && bcc.is_empty() { return Err(Error::Invalid); }
    let subject = header(m,"Subject")?;
    let sent = api.request("gmail","POST",&format!("{ROOT}/drafts/send"),Some(&json!({"id":key})))?;
    let msg = sent["id"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)?;
    let thread = sent["threadId"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)?;
    Ok(json!({"account":account,"messageRef":format!("gmail:msg:{msg}"),
        "threadRef":format!("gmail:thread:{thread}"),"subject":subject,"to":to,"cc":cc,"bcc":bcc}))
}

fn modify(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let targets = strings(p,"refs")?.into_iter().map(|reference|target(reference,account)).collect::<Result<Vec<_>>>()?;
    let add = strings(p,"add")?;
    let remove = strings(p,"remove")?;
    if targets.is_empty() || targets.len()>100 || add.len()>20 || remove.len()>20 ||
        (add.is_empty() && remove.is_empty()) ||
        add.iter().any(|a| remove.iter().any(|b| a.to_lowercase()==b.to_lowercase())) {
        return Err(Error::Invalid);
    }
    let mut labels = HashMap::new();
    for name in ["INBOX","UNREAD","IMPORTANT","STARRED"] {
        labels.insert(name.to_lowercase(),name.to_owned());
    }
    let names = add.iter().chain(&remove).map(|s| s.to_lowercase()).collect::<Vec<_>>();
    if names.iter().any(|s| matches!(s.as_str(),"trash"|"spam")) { return Err(Error::Denied); }
    let path = format!("{ROOT}/labels");
    if names.iter().any(|s| !labels.contains_key(s)) {
        let response = Mail(api).get(&path)?;
        for item in rows(&response,"labels")? {
            if item["type"]!="user" { continue; }
            let name = item["name"].as_str().ok_or(Error::Malformed)?.to_lowercase();
            let value = item["id"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)?;
            labels.entry(name).or_insert_with(|| value.to_owned());
        }
    }
    let removed = remove.iter().map(|s| labels.get(&s.to_lowercase()).cloned()
        .ok_or(Error::Missing)).collect::<Result<Vec<_>>>()?;
    let mut added = Vec::new();
    let mut created = Vec::new();
    for name in &add {
        let key = name.to_lowercase();
        if let Some(value) = labels.get(&key) { added.push(value.clone()); continue; }
        let made = api.request("gmail","POST",&path,Some(&json!({
            "name":name,"labelListVisibility":"labelShow","messageListVisibility":"show"
        })))?;
        let value = made["id"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)?.to_owned();
        created.push(made["name"].as_str().ok_or(Error::Malformed)?.to_owned());
        labels.insert(key,value.clone());
        added.push(value);
    }
    let fields = json!({"addLabelIds":added,"removeLabelIds":removed});
    let messages: Vec<_> = targets.iter().filter(|(kind,_)| *kind=="msg").map(|(_,key)|key.as_str()).collect();
    if !messages.is_empty() {
        let mut batch = fields.clone();
        batch["ids"] = json!(messages);
        api.request("gmail","POST",&format!("{ROOT}/messages/batchModify"),Some(&batch))?;
    }
    for (kind,key) in &targets {
        if *kind=="thread" {
            api.request("gmail","POST",&format!("{ROOT}/threads/{key}/modify"),Some(&fields))?;
        }
    }
    let refs = targets.iter().map(|(kind,key)| format!("gmail:{kind}:{key}")).collect::<Vec<_>>();
    Ok(json!({"account":account,"refs":refs,"added":add,"removed":remove,"created":created}))
}

#[cfg(test)]
mod immutable_tests {
    use super::*;
    struct Capture(std::sync::Mutex<Vec<String>>);
    impl Workspace for Capture {
        fn request(&self,_:&'static str,method:&'static str,path:&str,body:Option<&Value>)->Result<Value>{
            self.0.lock().unwrap().push(path.into());
            if method!="POST" || !path.ends_with("/messages/send") || body.unwrap()["raw"]!="Zm9v"{
                return Err(Error::Denied);
            }
            Ok(json!({"id":"m1","threadId":"t1"}))
        }
    }
    #[test]
    fn approved_reply_submits_immutable_bytes(){
        let capture=Capture(Default::default());
        let payload=json!({"raw":"Zm9v","threadId":"t1"});
        let result=ExactReply{account:"owner@example.org".into(),payload}.submit(&capture,&||true);
        assert!(result.is_ok());
        assert_eq!(capture.0.into_inner().unwrap(),["/gmail/v1/users/me/messages/send"]);
    }
}

/// Immutable local MIME. No API call is made until an owner has consumed
/// a separate decision and explicitly submits this value.
pub struct ExactReply {
    account:String,
    payload:Value,
}
impl ExactReply {
    pub fn prepare(account:&str,thread:&str,fields:&Value)->Result<Self>{
        if !id(thread) || !account.contains('@') || account.len()>320 || account.chars().any(char::is_whitespace){
            return Err(Error::Invalid)
        }
        Ok(Self{account:account.into(),payload:json!({"threadId":thread,"raw":message::exact_raw(fields)?})})
    }
    pub fn payload(&self)->&Value{&self.payload}
    pub fn submit(self,api:&dyn Workspace,current:&dyn Fn()->bool)->Result<String>{
        if !api.permits_action(&self.account,"google.gmail.send")||!current(){return Err(Error::Denied)}
        let sent=api.request_checked("gmail","POST","/gmail/v1/users/me/messages/send",Some(&self.payload),current)?;
        if sent["threadId"]!=self.payload["threadId"]{return Err(Error::Malformed)}
        sent["id"].as_str().filter(|s|id(s)).map(String::from).ok_or(Error::Malformed)
    }
}
