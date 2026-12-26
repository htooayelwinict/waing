//! Markdown lowered to a bounded Docs batchUpdate request. Docs has no
//! Markdown endpoint, so insertion is followed by explicit paragraph and text
//! styles rather than relying on whatever style precedes the insertion point.
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum Mark { Bold, Italic, Code }

struct Span { start: usize, end: usize, mark: Mark }
struct Link { start: usize, end: usize, url: String }
struct Paragraph { start: usize, end: usize, heading: Option<u8>, list: Option<bool> }

fn units(s: &str) -> usize { s.encode_utf16().count() }

fn mark(value: char) -> bool {
    matches!(value as u32,
        0x0300..=0x036f | 0x0900..=0x0903 | 0x093a..=0x093c | 0x093e..=0x094f |
        0x0951..=0x0957 | 0x0962..=0x0963)
}

fn word(c: Option<char>) -> bool { c.is_some_and(|value| value.is_alphanumeric() || mark(value) || value == '_') }

fn link_parts(input: &str) -> Option<(&str, &str, usize)> {
    let mut brackets = 1usize;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped { escaped = false; continue; }
        if character == '\\' { escaped = true; continue; }
        match character {
            '[' => brackets += 1,
            ']' => {
                brackets = brackets.checked_sub(1)?;
                if brackets != 0 || !input[index..].starts_with("](") { continue; }
                let destination = &input[index + 2..];
                let mut depth = 0usize;
                let mut escape = false;
                for (at, value) in destination.char_indices() {
                    if escape { escape = false; continue; }
                    if value == '\\' { escape = true; continue; }
                    match value {
                        '(' => depth += 1,
                        ')' if depth == 0 => return Some((&input[..index], &destination[..at], index + 2 + at + 1)),
                        ')' => depth -= 1,
                        value if value.is_whitespace() => return None,
                        _ => {}
                    }
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

fn code_span(tail: &str) -> Option<(&str, usize)> {
    let ticks = tail.bytes().take_while(|byte| *byte == b'`').count();
    let mut at = ticks;
    while at < tail.len() {
        let rest = &tail[at..];
        let run = rest.bytes().take_while(|byte| *byte == b'`').count();
        if run == ticks { return Some((&tail[ticks..at], at + ticks)); }
        at += run.max(rest.chars().next()?.len_utf8());
    }
    None
}

fn delimiter_ok(delimiter: char, before: Option<char>, content: &str, after: &str) -> bool {
    !content.is_empty() && !content.starts_with(char::is_whitespace) && !content.ends_with(char::is_whitespace)
        && (delimiter != '_' || (!word(before) && !word(after.trim_start_matches('_').chars().next())))
}

fn punctuation(c: char) -> bool {
    matches!(c, '!' | '"' | '#' | '$' | '%' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | '-' |
        '.' | '/' | ':' | ';' | '<' | '=' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '_' |
        '`' | '{' | '|' | '}' | '~')
}

/// Remove lightweight inline Markdown while retaining the resulting Docs
/// ranges in UTF-16 units, which are the index system Docs uses.
fn inline(source: &str, start: usize, spans: &mut Vec<Span>, links: &mut Vec<Link>) -> String {
    let mut out = String::new();
    let mut rest = source;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix('\\') {
            let mut chars = tail.chars();
            if let Some(ch) = chars.next().filter(|ch| punctuation(*ch)) {
                out.push(ch);
                rest = chars.as_str();
                continue;
            }
        }
        // Consume glob prefixes together so the second star in **/ cannot
        // become an opening delimiter paired with the next wildcard.
        if rest.starts_with("**/") || rest.starts_with("*/") || rest.starts_with("*.") {
            let stars = if rest.starts_with("**/") { 2 } else { 1 };
            out.push_str(&rest[..stars]);
            rest = &rest[stars..];
            continue;
        }
        if let Some(tail) = rest.strip_prefix("**") {
            if let Some(end) = tail.find("**") {
                let content = &tail[..end];
                if !delimiter_ok('*', out.chars().last(), content, &tail[end + 2..]) { /* retain literal delimiters */ }
                else {
                let at = start + units(&out);
                let shown = inline(content, at, spans, links);
                let finish = at + units(&shown);
                out.push_str(&shown);
                if finish > at { spans.push(Span { start: at, end: finish, mark: Mark::Bold }); }
                rest = &tail[end + 2..];
                continue;
                }
            }
        }
        if let Some(tail) = rest.strip_prefix("__") {
            if let Some(end) = tail.find("__") {
                let content = &tail[..end];
                if !delimiter_ok('_', out.chars().last(), content, &tail[end + 2..]) { /* retain literal delimiters */ }
                else {
                let at = start + units(&out);
                let shown = inline(content, at, spans, links);
                let finish = at + units(&shown);
                out.push_str(&shown);
                if finish > at { spans.push(Span { start: at, end: finish, mark: Mark::Bold }); }
                rest = &tail[end + 2..];
                continue;
                }
            }
        }
        if rest.starts_with('`') {
            if let Some((raw, end)) = code_span(rest) {
                let at = start + units(&out);
                let shown = raw.strip_prefix(' ').and_then(|s| s.strip_suffix(' ')).filter(|s| !s.bytes().all(|byte| byte == b' ')).unwrap_or(raw);
                let finish = at + units(shown);
                out.push_str(shown);
                if finish > at { spans.push(Span { start: at, end: finish, mark: Mark::Code }); }
                rest = &rest[end..];
                continue;
            }
        }
        if let Some(tail) = rest.strip_prefix('[') {
            if let Some((label, url, end)) = link_parts(tail) {
                if url.starts_with("https://") || url.starts_with("http://") {
                    let at = start + units(&out);
                    let shown = inline(label, at, spans, links);
                    let finish = at + units(&shown);
                    out.push_str(&shown);
                    if finish > at { links.push(Link { start: at, end: finish, url: url.replace("\\)", ")") }); }
                    rest = &tail[end..];
                    continue;
                }
            }
        }
        let mut chars = rest.chars();
        let Some(ch) = chars.next() else { break; };
        if matches!(ch, '*' | '_') {
            let delimiter = ch;
            let tail = chars.as_str();
            if let Some(end) = tail.find(delimiter) {
                let content = &tail[..end];
                if delimiter_ok(delimiter, out.chars().last(), content, &tail[end + delimiter.len_utf8()..]) {
                    let at = start + units(&out);
                    let shown = inline(content, at, spans, links);
                    let finish = at + units(&shown);
                    out.push_str(&shown);
                    if finish > at { spans.push(Span { start: at, end: finish, mark: Mark::Italic }); }
                    rest = &tail[end + delimiter.len_utf8()..];
                    continue;
                }
            }
        }
        out.push(ch);
        rest = chars.as_str();
    }
    out
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&hashes) || !line.as_bytes().get(hashes).is_some_and(u8::is_ascii_whitespace) { return None; }
    let text = line[hashes..].trim_start();
    let trimmed = text.trim_end();
    let text = match trimmed.rfind(char::is_whitespace) {
        Some(at) if trimmed[at..].trim().bytes().all(|byte| byte == b'#') => trimmed[..at].trim_end(),
        _ if trimmed.bytes().all(|byte| byte == b'#') => "",
        _ => trimmed,
    };
    Some((hashes as u8, text))
}

fn list(line: &str) -> Option<(bool, usize, &str)> {
    let mut bytes=0usize; let mut indent=0usize;
    for ch in line.chars() { match ch { ' ' => {indent+=1;bytes+=1}, '\t' => {indent+=2;bytes+=1}, _ => break } }
    let rest = &line[bytes..];
    if let Some(value) = rest.strip_prefix("- ").or_else(|| rest.strip_prefix("* ")).or_else(|| rest.strip_prefix("+ ")) {
        return Some((false, indent / 2, value));
    }
    let digits = rest.bytes().take_while(|byte| byte.is_ascii_digit()).count();
    if digits > 0 && matches!(rest.as_bytes().get(digits).copied(), Some(b'.' | b')')) && rest.as_bytes().get(digits + 1).copied() == Some(b' ') {
        return Some((true, indent / 2, &rest[digits + 2..]));
    }
    None
}

fn separator(line: &str) -> bool {
    let mut marker:Option<u8>=None;
    let mut count=0usize;
    for byte in line.trim().bytes() {
        if matches!(byte,b' ' | b'\t') {continue;}
        if !matches!(byte,b'-' | b'_' | b'*') || marker.is_some_and(|value|value!=byte) {return false;}
        marker=Some(byte);
        count+=1;
    }
    count>=3
}
fn table_separator(line: &str) -> bool {
    let text=line.trim();
    text.contains('|') && text.split('|').filter(|part|!part.trim().is_empty()).all(|part| {
        let part=part.trim().trim_matches(':'); part.len()>=3 && part.bytes().all(|byte|byte==b'-')
    })
}

/// Requests which append Markdown as paragraphs, headings, lists and the
/// supported inline marks. Unsupported block syntax remains readable text.
pub(super) fn append_requests(markdown: &str, index: u64, has_content: bool, tab_id: Option<&str>) -> Vec<Value> {
    let mut plain = Vec::new();
    let mut spans = Vec::new();
    let mut links = Vec::new();
    let mut paragraphs = Vec::new();
    let mut offset = 0usize;
    let mut code = false;
    for raw in markdown.replace("\r\n", "\n").replace('\r', "\n").lines() {
        if raw.trim_start().starts_with("```") { code = !code; continue; }
        if raw.trim().is_empty() || (!code && (separator(raw) || table_separator(raw))) { continue; }
        let base = offset + usize::from(!plain.is_empty());
        let (line, heading, listed) = if code {
            (raw, None, None)
        } else if let Some((level, text)) = heading(raw.trim()) {
            (text, Some(level), None)
        } else if let Some((numbered, level, text)) = list(raw) {
            let prefix = "\t".repeat(level);
            let joined = format!("{prefix}{text}");
            let at = base;
            let shown = inline(&joined, at, &mut spans, &mut links);
            let end = at + units(&shown);
            plain.push(shown);
            paragraphs.push(Paragraph { start: at, end, heading: None, list: Some(numbered) });
            offset = end;
            continue;
        } else {
            (raw.trim_start().strip_prefix('>').map_or(raw, |tail| tail.strip_prefix(' ').unwrap_or(tail)), None, None)
        };
        let shown = if code {
            let end=base+units(line);
            if end>base { spans.push(Span { start:base,end,mark:Mark::Code }); }
            line.to_owned()
        } else { inline(line, base, &mut spans, &mut links) };
        let end = base + units(&shown);
        plain.push(shown);
        paragraphs.push(Paragraph { start: base, end, heading, list: listed });
        offset = end;
    }
    let text = plain.join("\n");
    if text.is_empty() { return Vec::new(); }
    let base = index as usize + usize::from(has_content);
    let shift = |at: usize| (base + at) as u64;
    let all = json!({"startIndex":index + u64::from(has_content), "endIndex":index + u64::from(has_content) + units(&text) as u64});
    let mut requests = vec![
        json!({"insertText":{"location":{"index":index},"text":format!("{}{}", if has_content { "\n" } else { "" }, text)}}),
        json!({"updateParagraphStyle":{"range":all.clone(),"paragraphStyle":{"namedStyleType":"NORMAL_TEXT"},"fields":"namedStyleType"}}),
        json!({"deleteParagraphBullets":{"range":all.clone()}}),
        json!({"updateTextStyle":{"range":all,"textStyle":{},"fields":"bold,italic,link,weightedFontFamily"}}),
    ];
    for paragraph in &paragraphs {
        if let Some(level) = paragraph.heading {
            requests.push(json!({"updateParagraphStyle":{"range":{"startIndex":shift(paragraph.start),"endIndex":shift(paragraph.end.max(paragraph.start + 1))},"paragraphStyle":{"namedStyleType":format!("HEADING_{level}")},"fields":"namedStyleType"}}));
        }
    }
    for span in spans {
        if span.end <= span.start { continue; }
        let (text_style, fields) = match span.mark {
            Mark::Bold => (json!({"bold":true}), "bold"),
            Mark::Italic => (json!({"italic":true}), "italic"),
            Mark::Code => (json!({"weightedFontFamily":{"fontFamily":"Roboto Mono"}}), "weightedFontFamily"),
        };
        requests.push(json!({"updateTextStyle":{"range":{"startIndex":shift(span.start),"endIndex":shift(span.end)},"textStyle":text_style,"fields":fields}}));
    }
    for link in links {
        requests.push(json!({"updateTextStyle":{"range":{"startIndex":shift(link.start),"endIndex":shift(link.end)},"textStyle":{"link":{"url":link.url}},"fields":"link"}}));
    }
    let mut at = 0usize;
    while at < paragraphs.len() {
        let Some(kind) = paragraphs[at].list else { at += 1; continue; };
        let start = paragraphs[at].start;
        let mut end = paragraphs[at].end;
        let mut next = at + 1;
        while next < paragraphs.len() && paragraphs[next].list == Some(kind) && paragraphs[next].start <= end + 1 {
            end = paragraphs[next].end;
            next += 1;
        }
        requests.push(json!({"createParagraphBullets":{"range":{"startIndex":shift(start),"endIndex":shift(end.max(start + 1))},"bulletPreset":if kind { "NUMBERED_DECIMAL_ALPHA_ROMAN" } else { "BULLET_DISC_CIRCLE_SQUARE" }}}));
        at = next;
    }
    if let Some(tab_id) = tab_id {
        for request in &mut requests { with_tab(request, tab_id); }
    }
    requests
}

fn with_tab(value: &mut Value, tab_id: &str) {
    let Some(object) = value.as_object_mut() else { return; };
    for (key, nested) in object {
        if matches!(key.as_str(), "range" | "location") {
            if let Some(target) = nested.as_object_mut() { target.insert("tabId".into(), json!(tab_id)); }
        }
        with_tab(nested, tab_id);
    }
}


#[cfg(test)]
mod block_regressions {
    use super::*;
    fn inserted(markdown:&str)->String { append_requests(markdown,1,false,None)[0]["insertText"]["text"].as_str().unwrap().to_owned() }
    #[test]
    fn code_span_removes_one_pair_of_spaces_around_non_ascii_text() {
        assert_eq!(inserted("`  会議  `"), " 会議 ");
        assert_eq!(inserted("`    `"), "    ");
    }
    #[test]
    fn code_padding_strips_one_ascii_space_when_tab_is_inside() {
        assert_eq!(inserted("` \t `"), "\t");
        assert_eq!(inserted("`   `"), "   ");
        let requests=append_requests("😀 ` x `",1,false,None);
        let code=requests.iter().find(|request|request["updateTextStyle"]["textStyle"]["weightedFontFamily"].is_object()).unwrap();
        assert_eq!(code["updateTextStyle"]["range"], json!({"startIndex":4,"endIndex":5}));
    }
    #[test]
    fn headings_preserve_language_hashes_and_trim_only_closing_runs() {
        assert_eq!(heading("## ##"), Some((2, "")));
        assert!(append_requests("## ##", 1, false, None).is_empty());
        assert_eq!(inserted("# C#\n# C\\#\n## **C#** ##"), "C#\nC#\nC#");
        for (markdown,text) in [("## Changelog ##","Changelog"),("# Title #\t #","Title #"),
            ("### foo ###   ","foo"),("## C#","C#"),("## foo#","foo#"),
            ("### foo ### b","foo ### b"),("## title \\#","title #"),
            ("### foo \\###","foo ###"),("## foo #\\##","foo ###")] {
            assert_eq!(inserted(markdown),text, "{markdown}");
        }
        let requests=append_requests("## **C#** ##",1,false,None);
        let bold=requests.iter().find(|request|request["updateTextStyle"]["textStyle"]["bold"]==true).unwrap();
        assert_eq!(bold["updateTextStyle"]["range"], json!({"startIndex":1,"endIndex":3}));
    }
    #[test]
    fn thematic_breaks_and_globs_remain_plain_lines() {
        for rule in ["* * *","- - -","_ _ _","---","-  -  -  -"] {
            assert_eq!(inserted(&format!("Intro\n\n{rule}\n\nNext")),"Intro\nNext", "{rule}");
        }
        for glob in ["src/**/*.ts","**/*.ts and *.js","*.ts and *.js","rm *.tmp *.bak"] {
            let requests=append_requests(glob,1,false,None);
            assert_eq!(requests[0]["insertText"]["text"],glob, "{glob}");
            assert!(!requests.iter().any(|request|request["updateTextStyle"]["textStyle"]["italic"]==true));
        }
        let requests=append_requests("😀 Run *both*",1,false,None);
        let italic=requests.iter().find(|request|request["updateTextStyle"]["textStyle"]["italic"]==true).unwrap();
        assert_eq!(italic["updateTextStyle"]["range"],json!({"startIndex":8,"endIndex":12}));
    }
    #[test]
    fn underscores_stay_in_unicode_words_but_allow_trailing_literal_underscores() {
        for line in ["첨부: 회의록_2024_최종.docx","हिंदी_नोट्स_ फ़ाइल","café_note_ x",
            "Set APP__DATABASE__URL first"] {
            let requests=append_requests(line,1,false,None);
            assert_eq!(requests[0]["insertText"]["text"],line, "{line}");
            assert!(!requests.iter().any(|request|request["updateTextStyle"]["textStyle"]["bold"]==true
                || request["updateTextStyle"]["textStyle"]["italic"]==true));
        }
        assert_eq!(inserted("__foo___"),"foo_");
        let requests=append_requests("__foo___",1,false,None);
        let bold=requests.iter().find(|request|request["updateTextStyle"]["textStyle"]["bold"]==true).unwrap();
        assert_eq!(bold["updateTextStyle"]["range"],json!({"startIndex":1,"endIndex":4}));
    }
}

#[test]
fn glob_and_emphasis_on_one_line_keep_distinct_ranges() {
    let requests = append_requests("😀 **/*.rs and *docs*", 1, false, None);
    assert_eq!(requests[0]["insertText"]["text"], "😀 **/*.rs and docs");
    let italics: Vec<_> = requests.iter()
        .filter(|row| row["updateTextStyle"]["textStyle"]["italic"] == true)
        .map(|row| &row["updateTextStyle"]["range"])
        .collect();
    assert_eq!(italics, vec![&json!({"startIndex":16,"endIndex":20})]);
}
