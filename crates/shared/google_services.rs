//! Google Workspace permissions and local request validation. No HTTP
//! operation is enabled by an account or service descriptor.
use serde_json::{Value, json};


pub const SERVICES: [&str; 6] = ["gmail","calendar","drive","docs","sheets","contacts"];
pub const CHOICES: [&str; 3] = ["gmail","calendar","files"];

fn scopes(service: &str) -> &'static [&'static str] {
    match service {
        "gmail" => &["gmail.modify"],
        "calendar" => &["calendar.events","calendar.calendarlist.readonly","calendar.events.freebusy"],
        "drive" => &["drive"],
        "docs" => &["documents"],
        "sheets" => &["spreadsheets"],
        "contacts" => &["contacts.readonly","contacts.other.readonly","directory.readonly"],
        _ => &[],
    }
}

fn scope(name: &str) -> String { format!("https://www.googleapis.com/auth/{name}") }

pub fn ready(service: &str, granted: &[String]) -> bool {
    SERVICES.contains(&service) && scopes(service).iter().all(|s| granted.contains(&scope(s)))
}

/// Adding a choice never loses previously granted Workspace scopes. Unknown
/// external privileges are never requested on the user's behalf.
pub fn requested_scopes(granted: &[String], choices: &[&str]) -> Option<Vec<String>> {
    if choices.iter().any(|name| !CHOICES.contains(name)) { return None; }
    let mut out = vec!["openid".to_owned(), "email".to_owned()];
    for service in ["contacts","gmail","calendar","drive","docs","sheets"] {
        let selected = match service {
            "contacts" => true,
            "drive" | "docs" | "sheets" => choices.contains(&"files"),
            _ => choices.contains(&service),
        };
        for s in scopes(service) {
            let uri = scope(s);
            if selected || granted.contains(&uri) { out.push(uri); }
        }
    }
    Some(out)
}

pub struct Spec {
    pub service: &'static str,
    pub write: bool,
    method: &'static str,
    required: &'static str,
    optional: &'static str,
}

/// Pinned google-read, google-write and google-files contracts. Credentials
/// and actor fields are never parameters of a service operation.
pub fn describe(action: &str) -> Option<Spec> {
    let (_, method) = action.strip_prefix("google.")?.split_once('.')?;
    let service = SERVICES.into_iter().find(|s| action.split('.').nth(1) == Some(*s))?;
    let (method, write, required, optional) = match (service,method) {
        ("gmail","search") => ("search",false,"query","pageToken limit"),
        ("gmail","attachment") => ("attachment",false,"ref",""),
        ("gmail","draft") => ("draft",true,"","to cc bcc subject body replyTo replyAll forward draft attachments"),
        ("gmail","send") => ("send",true,"ref",""),
        ("gmail","modify") => ("modify",true,"refs","add remove"),
        ("calendar","calendars") => ("calendars",false,"",""),
        ("calendar","list") => ("list",false,"","calendar from to pageToken"),
        ("calendar","get") => ("get",false,"ref","calendar"),
        ("calendar","create") => ("create",true,"","calendar title start end duration tz where body with allDay meet notify repeat"),
        ("calendar","update") => ("update",true,"ref","calendar title start end duration tz where body with allDay meet notify series without"),
        ("calendar","delete") => ("delete",true,"ref","calendar series notify"),
        ("calendar","respond") => ("respond",true,"ref answer","calendar series"),
        ("calendar","suggestTime") => ("suggestTime",false,"with duration","hours from to"),
        ("contacts","find") => ("find",false,"query",""),
        ("drive","search") => ("search",false,"","query in pageToken limit"),
        ("drive","list") => ("list",false,"folder","pageToken limit"),
        ("drive","download") => ("download",false,"ref",""),
        ("drive","upload") => ("upload",true,"name data","folder convert"),
        ("drive","mkdir") => ("mkdir",true,"name","in"),
        ("drive","move") => ("move",true,"ref folder",""),
        ("drive","share") => ("share",true,"ref with role","notify"),
        ("gmail"|"docs"|"drive","read") => ("read",false,"ref","offset"),
        ("docs","create") => ("create",true,"title markdown","folder"),
        ("docs","append") => ("append",true,"ref markdown",""),
        ("docs","replace") => ("replace",true,"ref pairs","suggest all matchCase"),
        ("docs","comment") => ("comment",true,"ref text","on"),
        ("sheets","create") => ("create",true,"title",""),
        ("sheets","read") => ("read",false,"ref","tab range"),
        ("sheets","write") => ("write",true,"ref range values","tab formulas"),
        ("sheets","append") => ("append",true,"ref values","tab formulas"),
        ("sheets","upsert") => ("upsert",true,"ref values key","tab formulas"),
        _ => return None,
    };
    Some(Spec { service, method, write, required, optional })
}

fn string(v: &Value, limit: usize, empty: bool) -> bool {
    v.as_str().is_some_and(|s| (empty || !s.trim().is_empty()) && s.encode_utf16().count() <= limit)
}

fn list(v: &Value, min: usize, max: usize, check: impl Fn(&Value) -> bool) -> bool {
    v.as_array().is_some_and(|a| (min..=max).contains(&a.len()) && a.iter().all(check))
}

fn a1(s: &str) -> bool {
    let mut count = 0;
    s.bytes().any(|b| b.is_ascii_alphanumeric()) && s.split(':').all(|part| {
        count += 1;
        let letters = part.bytes().take_while(u8::is_ascii_alphabetic).count();
        count <= 2 && letters <= 3 && part.bytes().skip(letters).all(|b| b.is_ascii_digit())
    })
}

impl Spec {
    /// Closed provider-facing JSON Schema. `accepts` remains the authority for
    /// exact bounds and cross-field semantics; this projection guides callers.
    pub fn parameters(&self) -> Value {
        let mut properties=serde_json::Map::new();
        for name in self.required.split_whitespace().chain(self.optional.split_whitespace()) {
            properties.insert(name.into(), self.schema_field(name));
        }
        json!({"type":"object","properties":properties,"required":self.required.split_whitespace().collect::<Vec<_>>(),"additionalProperties":false})
    }

    fn schema_field(&self, name:&str) -> Value {
        match name {
            "limit"=>json!({"type":"integer","minimum":1,"maximum":50}),
            "offset"=>json!({"type":"integer","minimum":0}),
            "series"|"notify"|"allDay"|"meet"|"convert"|"suggest"|"all"|"matchCase"|"formulas"|"replyAll"=>json!({"type":"boolean"}),
            "answer"=>json!({"type":"string","enum":["accept","decline","maybe"]}),
            "role"=>json!({"type":"string","enum":["reader","commenter","writer"]}),
            "refs"=>json!({"type":"array","minItems":1,"maxItems":100,"items":{"type":"string","minLength":1,"maxLength":2048}}),
            "add"|"remove"=>json!({"type":"array","minItems":0,"maxItems":20,"items":{"type":"string","maxLength":1024}}),
            "attachments"=>json!({"type":"array","minItems":0,"maxItems":20,"items":{"type":"object","properties":{"name":{"type":"string","minLength":1,"maxLength":255},"data":{"type":"string"}},"required":["name","data"],"additionalProperties":false}}),
            "pairs"=>json!({"type":"array","minItems":1,"maxItems":500,"items":{"type":"object","properties":{"old":{"type":"string","minLength":1,"maxLength":10000},"new":{"type":"string","maxLength":10000}},"required":["old","new"],"additionalProperties":false}}),
            "values"=>json!({"type":"array","minItems":1,"maxItems":20000,"items":{"type":"array","maxItems":1000,"items":{"type":["null","number","boolean","string"]}}}),
            "with" if self.method=="share"=>json!({"type":"array","minItems":1,"maxItems":50,"items":{"type":"string","minLength":1,"maxLength":320}}),
            "with" if self.method=="suggestTime"=>json!({"type":"array","minItems":1,"maxItems":49,"items":{"type":"string","minLength":1,"maxLength":512}}),
            "to" if self.service=="calendar"=>json!({"type":"string","minLength":1,"maxLength":1024}),
            "to"|"cc"|"bcc"|"with"|"without"=>json!({"type":"array","minItems":0,"maxItems":100,"items":{"type":"string","maxLength":512}}),
            "subject"=>json!({"type":"string","maxLength":998}),
            "body"=>json!({"type":"string","maxLength":200000}),
            "data"=>json!({"type":"string"}),
            "markdown"=>json!({"type":"string","minLength":if self.method=="create" {0}else{1}}),
            "text"=>json!({"type":"string","minLength":1,"maxLength":1900}),
            "on"=>json!({"type":"string","minLength":1,"maxLength":10000}),
            "range"=>json!({"type":"string","minLength":1}),
            "tab"|"key"=>json!({"type":"string","minLength":1,"maxLength":200}),
            "query" if self.service=="contacts"=>json!({"type":"string","minLength":1,"maxLength":200}),
            "query" if self.service=="drive"=>json!({"type":"string","maxLength":500}),
            _=>json!({"type":"string","minLength":1,"maxLength":2048}),
        }
    }

    pub fn accepts(&self, params: &Value) -> bool {
        let Some(m) = params.as_object() else { return false };
        self.required.split_whitespace().all(|k| m.contains_key(k))
            && m.iter().all(|(k,v)| self.required.split_whitespace().chain(self.optional.split_whitespace())
                .any(|field| field == k) && self.field(k,v))
    }

    fn field(&self, k: &str, v: &Value) -> bool {
        match k {
            "limit" => v.as_u64().is_some_and(|n| (1..=50).contains(&n)),
            "offset" => v.is_u64(),
            "series"|"notify"|"allDay"|"meet"|"convert"|"suggest"|"all"|"matchCase"|"formulas"|"replyAll" => v.is_boolean(),
            "answer" => matches!(v.as_str(),Some("accept"|"decline"|"maybe")),
            "role" => matches!(v.as_str(),Some("reader"|"commenter"|"writer")),
            "ref"|"replyTo"|"forward"|"draft"|"folder"|"in"|"pageToken" => string(v,2048,false),
            "query" if self.service=="contacts" => string(v,200,false),
            "query" if self.service=="drive" => string(v,500,true),
            "query" => string(v,2048,false),
            "refs" => list(v,1,100,|s| string(s,2048,false)),
            "add"|"remove" => list(v,0,20,|s| string(s,1024,false)),
            "attachments" => list(v,0,20,|a| a.as_object().is_some_and(|m| m.len()==2)
                && string(&a["name"],255,false) && a["data"].is_string()),
            "with" if self.method=="share" => list(v,1,50,|s| string(s,320,false)
                && s.as_str().is_some_and(|s| s.split_once('@').is_some_and(|(a,b)| !a.is_empty() && !b.is_empty()))),
            "with" if self.method=="suggestTime" => list(v,1,49,|s| string(s,512,false)),
            "to" if self.service=="calendar" => string(v,1024,false),
            "to"|"cc"|"bcc"|"with"|"without" => list(v,0,100,|s| string(s,512,false)),
            "subject" => string(v,998,true),
            "body" => string(v,200_000,true),
            "data" => v.is_string(),
            "markdown" => v.as_str().is_some_and(|s| self.method=="create" || !s.is_empty()),
            "pairs" => list(v,1,500,|p| p.as_object().is_some_and(|m| m.len()==2)
                && string(&p["old"],10_000,false) && string(&p["new"],10_000,true)),
            "text" => string(v,1900,false),
            "on" => string(v,10_000,false),
            "range" => v.as_str().is_some_and(|s| a1(s.trim())),
            "tab"|"key" => string(v,200,false),
            "values" => list(v,1,20_000,|row| list(row,0,1000,|cell|
                cell.is_null() || cell.is_number() || cell.is_boolean() || string(cell,50_000,true))),
            _ => string(v,1024,false),
        }
    }
}


#[cfg(test)]
mod schema_regressions {
    use super::*;
    #[test]
    fn gmail_search_schema_requires_query_and_bounds_the_limit() {
        let schema = describe("google.gmail.search").unwrap().parameters();
        assert_eq!(schema["required"], serde_json::json!(["query"]));
        assert_eq!(schema["properties"]["limit"]["minimum"], 1);
        assert_eq!(schema["properties"]["limit"]["maximum"], 50);
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn docs_replace_schema_is_closed_and_projects_nested_pairs() {
        let schema = describe("google.docs.replace").unwrap().parameters();
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], serde_json::json!(["ref", "pairs"]));
        assert_eq!(schema["properties"]["pairs"]["type"], "array");
        assert_eq!(schema["properties"]["pairs"]["items"]["additionalProperties"], false);
        assert_eq!(schema["properties"]["pairs"]["items"]["required"], serde_json::json!(["old", "new"]));
    }
    #[test]
    fn calendar_schema_has_enum_booleans_and_closed_arrays() {
        let schema = describe("google.calendar.respond").unwrap().parameters();
        assert_eq!(schema["properties"]["answer"]["enum"], serde_json::json!(["accept", "decline", "maybe"]));
        assert_eq!(schema["properties"]["series"]["type"], "boolean");
        assert_eq!(schema["additionalProperties"], false);
    }
}
