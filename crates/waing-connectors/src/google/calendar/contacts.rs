//! People API contact lookup across personal, other, and directory sources.
use super::{Error, Result, Workspace, encode, rows};
use serde_json::{Value, json};

const ROOT: &str = "/v1";
const MASK: &str = "names,emailAddresses,organizations";

fn query_path(path: &str, query: &str, mask: &str, directory: bool) -> String {
    let mut out = format!("{ROOT}/{path}?query={}&readMask={}&pageSize=10", encode(query), encode(mask));
    if directory { out.push_str("&sources=DIRECTORY_SOURCE_TYPE_DOMAIN_PROFILE&sources=DIRECTORY_SOURCE_TYPE_DOMAIN_CONTACT"); }
    out
}

fn people(data: &Value, field: &str) -> Result<Vec<Value>> {
    let values = rows(data, field)?;
    values.iter().map(|value| {
        let person = value.get("person").unwrap_or(value);
        person.is_object().then(|| person.clone()).ok_or(Error::Malformed)
    }).collect()
}

fn search(api: &dyn Workspace, source: &str, query: &str) -> Result<Vec<Value>> {
    match source {
        "contacts" => {
            let warm = query_path("people:searchContacts", "", "names", false);
            api.request("contacts", "GET", &warm, None)?;
            people(&api.request("contacts", "GET", &query_path("people:searchContacts",query,MASK,false),None)?, "results")
        }
        "other" => {
            let warm = query_path("otherContacts:search", "", "names", false);
            api.request("contacts", "GET", &warm, None)?;
            people(&api.request("contacts", "GET", &query_path("otherContacts:search",query,"names,emailAddresses",false),None)?, "results")
        }
        "directory" => people(&api.request("contacts", "GET", &query_path("people:searchDirectoryPeople",query,MASK,true),None)?, "people"),
        _ => Err(Error::Invalid),
    }
}

pub fn find(api: &dyn Workspace, account: &str, query: &str) -> Result<Value> {
    let query = query.trim();
    if account.is_empty() || query.is_empty() || query.encode_utf16().count()>200 { return Err(Error::Invalid); }
    let mut seen = std::collections::BTreeSet::new();
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for source in ["contacts", "other", "directory"] {
        match search(api,source,query) {
            Ok(people) => for person in people {
                let mut emails = Vec::new();
                for entry in rows(&person,"emailAddresses")? {
                    let email = entry["value"].as_str().map(|s|s.trim().to_ascii_lowercase()).filter(|s|!s.is_empty());
                    if let Some(email)=email.filter(|email|seen.insert(email.clone())) { emails.push(Value::String(email)); }
                }
                if emails.is_empty() { continue; }
                let first = emails[0].as_str().unwrap_or_default();
                let name = rows(&person,"names")?.first().and_then(|name|name["displayName"].as_str()).unwrap_or(first);
                let organization = rows(&person,"organizations")?.first();
                let title = organization.and_then(|v|v["title"].as_str()).unwrap_or("");
                let company = organization.and_then(|v|v["name"].as_str()).unwrap_or("");
                let joined = [title,company].into_iter().filter(|s|!s.is_empty()).collect::<Vec<_>>().join(", ");
                let mut row=json!({"name":name,"emails":emails,"source":source});
                if !joined.is_empty() { row["title"]=json!(joined); }
                found.push(row);
            },
            Err(error) => skipped.push(json!({"source":source,"reason":format!("{error:?}")})),
        }
    }
    Ok(json!({"account":account,"query":query,"people":found,"skipped":skipped}))
}
