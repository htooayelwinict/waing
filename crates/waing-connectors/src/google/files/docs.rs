//! Google Docs operations. Edits first read the current document and use the
//! revision Google returned, so stale or ambiguous text is never changed.
use super::{target, DOC};
use crate::google::{encode, id as valid_id, rows, Error, Result, Workspace};
use serde_json::{json, Value};

mod markdown;

const DOCS: &str = "/v1/documents";
const DRIVE: &str = "/drive/v3/files";
const PAGE: usize = 16_000;

fn required<'a>(p: &'a Value, name: &str) -> Result<&'a str> {
    p[name].as_str().map(str::trim).filter(|value| !value.is_empty()).ok_or(Error::Invalid)
}

fn document(api: &dyn Workspace, reference: &str) -> Result<Value> {
    let id = target(reference)?;
    let path = format!("{DOCS}/{id}?includeTabsContent=true&suggestionsViewMode=SUGGESTIONS_INLINE");
    let doc = api.request("docs", "GET", &path, None)?;
    if doc["documentId"].as_str() != Some(id) { return Err(Error::Malformed); }
    Ok(doc)
}

fn doc_link(id: &str) -> String { format!("https://docs.google.com/document/d/{id}/edit") }

fn first_tab_content(doc: &Value) -> (&[Value], Option<&str>) {
    if let Some(tab) = doc["tabs"].as_array().and_then(|tabs| tabs.first()) {
        return (tab["documentTab"]["body"]["content"].as_array().map(Vec::as_slice).unwrap_or(&[]),
            tab["tabProperties"]["tabId"].as_str());
    }
    (doc["body"]["content"].as_array().map(Vec::as_slice).unwrap_or(&[]), None)
}

fn tab_content<'a>(doc: &'a Value) -> Vec<&'a Value> {
    let mut content = Vec::new();
    if let Some(tabs) = doc["tabs"].as_array() {
        fn walk<'a>(tab: &'a Value, out: &mut Vec<&'a Value>) {
            if let Some(body) = tab["documentTab"]["body"]["content"].as_array() { out.extend(body); }
            if let Some(children) = tab["childTabs"].as_array() {
                for child in children { walk(child, out); }
            }
        }
        for tab in tabs { walk(tab, &mut content); }
    } else if let Some(body) = doc["body"]["content"].as_array() {
        content.extend(body);
    }
    content
}

fn element_text(element: &Value, suggestions: &mut usize, positions: &mut Vec<usize>) -> Result<String> {
    let mut text = String::new();
    if let Some(table) = element["table"]["tableRows"].as_array() {
        for row in table {
            let mut cells = Vec::new();
            for cell in rows(row, "tableCells")? {
                let mut cell_text = String::new();
                for entry in rows(cell, "content")? { cell_text.push_str(&element_text(entry, suggestions, positions)?); }
                cells.push(cell_text.trim().replace('|', "\\|"));
            }
            if !cells.is_empty() { text.push_str("| "); text.push_str(&cells.join(" | ")); text.push_str(" |\n"); }
        }
        return Ok(text);
    }
    let paragraph = &element["paragraph"];
    for part in rows(paragraph, "elements")? {
        let run = &part["textRun"];
        let value = run["content"].as_str().unwrap_or_default();
        let inserted = rows(run, "suggestedInsertionIds")?.len();
        let deleted = rows(run, "suggestedDeletionIds")?.len();
        *suggestions += inserted + deleted;
        let start = part["startIndex"].as_u64().unwrap_or(0) as usize;
        for (offset, character) in value.trim_end_matches('\n').char_indices() {
            positions.extend(std::iter::repeat_n(start + offset, character.len_utf16()));
        }
        if deleted > 0 { text.push_str("[-"); text.push_str(value.trim_end_matches('\n')); text.push_str("-]"); }
        else if inserted > 0 { text.push_str("[+"); text.push_str(value.trim_end_matches('\n')); text.push_str("+]"); }
        else { text.push_str(value.trim_end_matches('\n')); }
    }
    if text.is_empty() { return Ok(text); }
    let style = paragraph["paragraphStyle"]["namedStyleType"].as_str().unwrap_or_default();
    let prefix = style.strip_prefix("HEADING_").and_then(|level| level.parse::<usize>().ok())
        .filter(|level| (1..=6).contains(level)).map(|level| "#".repeat(level));
    Ok(match prefix { Some(prefix) => format!("{prefix} {text}\n"), None => format!("{text}\n") })
}

fn rendered(doc: &Value) -> Result<(String, usize, Vec<usize>)> {
    let mut suggestions = 0usize;
    let mut positions = Vec::new();
    let mut out = String::new();
    for element in tab_content(doc) { out.push_str(&element_text(element, &mut suggestions, &mut positions)?); }
    Ok((out.trim().to_owned(), suggestions, positions))
}

fn clip(text: &str, offset: usize) -> Result<(&str, usize, usize)> {
    let total = text.encode_utf16().count();
    if offset > total { return Err(Error::Invalid); }
    let mut seen = 0usize;
    let mut start = text.len();
    let mut end = text.len();
    for (index, character) in text.char_indices() {
        if seen == offset { start = index; }
        if seen >= offset && seen.saturating_sub(offset) + character.len_utf16() > PAGE { end = index; break; }
        seen += character.len_utf16();
    }
    if offset == total { start = text.len(); }
    if end < start { end = start; }
    Ok((&text[start..end], offset + text[start..end].encode_utf16().count(), total))
}

fn written(account: &str, doc: &Value, done: &str) -> Result<Value> {
    let id = doc["documentId"].as_str().filter(|value| valid_id(value)).ok_or(Error::Malformed)?;
    Ok(json!({"account":account,"id":id,"title":doc["title"].as_str().unwrap_or_default(),"link":doc_link(id),"done":done}))
}

fn revision_body(doc: &Value, requests: Vec<Value>, suggest: bool) -> Value {
    let mut body = json!({"requests":requests});
    if let Some(revision) = doc["revisionId"].as_str() {
        body["writeControl"] = json!({"requiredRevisionId":revision});
    }
    if suggest {
        body["writeControl"]["writeMode"] = json!("SUGGEST");
    }
    body
}

fn batch(api: &dyn Workspace, doc: &Value, requests: Vec<Value>, suggest: bool) -> Result<Value> {
    let id = doc["documentId"].as_str().filter(|value| valid_id(value)).ok_or(Error::Malformed)?;
    api.request("docs", "POST", &format!("{DOCS}/{id}:batchUpdate"), Some(&revision_body(doc, requests, suggest)))
}

fn ellipsize(value: &str, limit: usize) -> String {
    let mut used = 0usize;
    for (index, character) in value.char_indices() {
        used += character.len_utf16();
        if used > limit { return format!("{}…", &value[..index]); }
    }
    value.to_owned()
}

fn open_comments(api: &dyn Workspace, id: &str, max_pages: usize) -> Result<(Vec<Value>, bool)> {
    let fields = encode("nextPageToken,comments(content,resolved,deleted,author(displayName),quotedFileContent(value),replies(content,deleted,author(displayName)))");
    let mut token: Option<String> = None;
    let mut comments = Vec::new();
    for page in 0..max_pages {
        let mut path = format!("{DRIVE}/{id}/comments?supportsAllDrives=true&fields={fields}&pageSize=100");
        if let Some(value) = &token { path.push_str(&format!("&pageToken={}", encode(value))); }
        let response = match api.request("drive", "GET", &path, None) {
            Ok(value) => value,
            Err(_error) if page > 0 => return Ok((comments, true)),
            Err(error) => return Err(error),
        };
        for comment in rows(&response, "comments")? {
            if comment["resolved"] == true || comment["deleted"] == true { continue; }
            let mut result = json!({
                "author":ellipsize(comment["author"]["displayName"].as_str().unwrap_or("someone"),80),
                "text":ellipsize(comment["content"].as_str().unwrap_or_default(),500),
                "replies":[]
            });
            if let Some(quote) = comment["quotedFileContent"]["value"].as_str().filter(|value| !value.is_empty()) {
                result["quote"] = json!(ellipsize(quote, 200));
            }
            let replies = rows(comment, "replies")?;
            let shown = replies.iter().filter(|reply| reply["deleted"] != true && reply["content"].as_str().is_some_and(|value| !value.is_empty()))
                .collect::<Vec<_>>();
            result["replies"] = Value::Array(shown.into_iter().rev().take(3).rev().map(|reply| json!({
                "author":ellipsize(reply["author"]["displayName"].as_str().unwrap_or("someone"),80),
                "text":ellipsize(reply["content"].as_str().unwrap_or_default(),300)
            })).collect());
            comments.push(result);
        }
        token = response["nextPageToken"].as_str().map(str::to_owned);
        match &token {
            None => return Ok((comments, false)),
            Some(value) if !(1..=2048).contains(&value.len()) => return Err(Error::Malformed),
            _ => {}
        }
    }
    Ok((comments, true))
}

fn comments_in_budget(comments: &[Value]) -> Result<Vec<Value>> {
    let mut used = 0usize;
    let mut shown = Vec::new();
    for comment in comments {
        used += serde_json::to_string(comment).map_err(|_| Error::Malformed)?.len();
        if used > 3_000 { break; }
        shown.push(comment.clone());
    }
    Ok(shown)
}

fn read(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let doc = document(api, required(p, "ref")?)?;
    let (text, suggestions, _) = rendered(&doc)?;
    let offset = p["offset"].as_u64().unwrap_or(0) as usize;
    let (shown, to, total) = clip(&text, offset)?;
    let id = doc["documentId"].as_str().filter(|value| valid_id(value)).ok_or(Error::Malformed)?;
    let (comments, more_comments) = open_comments(api, id, if offset > 0 { 1 } else { 20 })?;
    let mut out = written(account, &doc, "")?;
    out.as_object_mut().ok_or(Error::Malformed)?.remove("done");
    out["text"] = json!(shown);
    out["suggestions"] = json!(suggestions);
    out["comments"] = Value::Array(if offset > 0 { Vec::new() } else { comments_in_budget(&comments)? });
    out["openComments"] = json!(comments.len());
    if more_comments { out["moreComments"] = json!(true); }
    if offset > 0 || to < total { out["part"] = json!({"from":offset,"to":to,"of":total}); }
    if to < total { out["nextOffset"] = json!(to); }
    Ok(out)
}

fn create(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let title = required(p, "title")?;
    let markdown = p["markdown"].as_str().ok_or(Error::Invalid)?;
    if title.len() > 1024 || markdown.len() > 1_000_000 { return Err(Error::Invalid); }
    let mut metadata = json!({"name":title,"mimeType":DOC});
    if let Some(folder) = p["folder"].as_str() {
        let id = target(folder)?;
        metadata["parents"] = json!([id]);
    }
    let path = format!("/upload/drive/v3/files?uploadType=multipart&supportsAllDrives=true&fields={}", encode("id,name,mimeType,webViewLink"));
    let file = api.upload(&path, &metadata, markdown.as_bytes(), "text/markdown")?;
    let id = file["id"].as_str().filter(|value| valid_id(value)).ok_or(Error::Malformed)?;
    let mut out = json!({"account":account,"id":id,"title":file["name"].as_str().unwrap_or(title),"link":file["webViewLink"].as_str().unwrap_or(&doc_link(id)),"done":"Created"});
    if metadata.get("parents").is_some() { out["folder"] = json!({"id":metadata["parents"][0],"name":p["folder"]}); }
    Ok(out)
}

fn append(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let doc = document(api, required(p, "ref")?)?;
    let markdown = required(p, "markdown")?;
    let (content, tab_id) = first_tab_content(&doc);
    let last = content.last();
    let index = last.and_then(|entry| entry["endIndex"].as_u64()).unwrap_or(2).saturating_sub(1);
    let has_content = last.and_then(|entry| entry["paragraph"]["elements"].as_array()).is_some_and(|elements|
        elements.iter().any(|element| element["textRun"]["content"].as_str().is_some_and(|value| !value.trim().is_empty())));
    let requests = markdown::append_requests(markdown, index, has_content, tab_id);
    if requests.is_empty() { return Err(Error::Invalid); }
    batch(api, &doc, requests, false)?;
    written(account, &doc, "Added to the end")
}

fn occurrences(haystack: &str, needle: &str, case_sensitive: bool) -> usize {
    let haystack = if case_sensitive { haystack.to_owned() } else { haystack.to_lowercase() };
    let needle = if case_sensitive { needle.to_owned() } else { needle.to_lowercase() };
    haystack.match_indices(&needle).count()
}

fn replace(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let doc = document(api, required(p, "ref")?)?;
    let (text, _, _) = rendered(&doc)?;
    let pairs = p["pairs"].as_array().filter(|pairs| !pairs.is_empty() && pairs.len() <= 500).ok_or(Error::Invalid)?;
    let all = p["all"] == true;
    let case_sensitive = p["matchCase"] == true;
    let mut requests = Vec::new();
    for pair in pairs {
        let old = required(pair, "old")?;
        let new = pair["new"].as_str().ok_or(Error::Invalid)?;
        if old.len() > 10_000 || new.len() > 10_000 || old.contains(['\n', '\u{b}']) { return Err(Error::Invalid); }
        let count = occurrences(&text, old, case_sensitive);
        if count == 0 || (count > 1 && !all) { return Err(Error::Invalid); }
        requests.push(json!({"replaceAllText":{"containsText":{"text":old,"matchCase":case_sensitive},"replaceText":new}}));
    }
    let answer = batch(api, &doc, requests, p["suggest"] == true)?;
    let changed = rows(&answer, "replies")?.iter().map(|reply| reply["replaceAllText"]["occurrencesChanged"].as_u64().unwrap_or(0)).sum::<u64>();
    written(account, &doc, &format!("{} {changed} change{}{}", if p["suggest"] == true { "Suggested" } else { "Made" }, if changed == 1 { "" } else { "s" }, if p["suggest"] == true { "; the owner accepts or rejects them in Docs" } else { "" }))
}

fn comment(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let doc = document(api, required(p, "ref")?)?;
    let id = doc["documentId"].as_str().filter(|value| valid_id(value)).ok_or(Error::Malformed)?;
    let text = required(p, "text")?;
    if text.len() > 1900 { return Err(Error::Invalid); }
    if let Some(on) = p["on"].as_str() {
        let (body, _, positions) = rendered(&doc)?;
        let matches = body.match_indices(on).collect::<Vec<_>>();
        if matches.len() != 1 { return Err(Error::Invalid); }
        let (start, _) = matches[0];
        let start_units = body[..start].encode_utf16().count();
        let end_units = start_units + on.encode_utf16().count();
        let start_index = *positions.get(start_units).ok_or(Error::Invalid)?;
        let end_index = positions.get(end_units.saturating_sub(1)).copied().unwrap_or(start_index) + 1;
        let answer = batch(api, &doc, vec![json!({"insertComment":{"content":text,"range":{"startIndex":start_index,"endIndex":end_index}}})], false)?;
        if answer["commentUpdateState"].as_str() != Some("ALL_SAVED") { return Err(Error::Unavailable); }
    } else {
        let path = format!("{DRIVE}/{id}/comments?supportsAllDrives=true&fields=id");
        let answer = api.request("drive", "POST", &path, Some(&json!({"content":text})))?;
        if answer["id"].as_str().filter(|value| !value.is_empty()).is_none() { return Err(Error::Malformed); }
    }
    written(account, &doc, if p.get("on").is_some() { "Commented on the quoted text" } else { "Commented on the doc" })
}

pub(super) fn run(api: &dyn Workspace, account: &str, action: &str, p: &Value) -> Result<Value> {
    match action {
        "google.docs.read" => read(api, account, p),
        "google.docs.create" => create(api, account, p),
        "google.docs.append" => append(api, account, p),
        "google.docs.replace" => replace(api, account, p),
        "google.docs.comment" => comment(api, account, p),
        _ => Err(Error::Invalid),
    }
}
