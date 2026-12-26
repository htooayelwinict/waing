//! Continuation cursors of the reference's pages (`paging.py:9-22`): the
//! place a page ended, bound to what was listed.
use super::{
    pyjson::{self, Json},
    store::{Result, value},
};

/// One page of records and where the next one starts (`types.py` `Page`).
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub items: Vec<Json>,
    pub next_cursor: Option<String>,
}

/// Where a cursor points: the order number and id of the last record seen.
/// No cursor is the start. A cursor made for another `scope` is refused.
///
/// Narrower than the reference on text neither program writes: padding must
/// be exact, the JSON must be UTF-8, the order number must fit 64 bits, and
/// `scope` is compared in the order given (the scopes in use are lists).
pub(super) fn cursor_value(cursor: Option<&str>, scope: &Json) -> Result<(i64, String)> {
    let Some(cursor) = cursor else {
        return Ok((0, String::new()));
    };
    let read = || {
        let found = pyjson::loads(std::str::from_utf8(&decode(cursor)?).ok()?)?;
        if !matches!(found, Json::Map(_)) || found.get("scope")? != scope {
            return None;
        }
        // An integer only: Python's `type(...) is int` refuses true and 1.0.
        let Json::Int(_) = found.get("sequence")? else {
            return None;
        };
        let order = found.get("sequence")?.as_i64().filter(|n| *n >= 0)?;
        Some((order, found.get("id")?.as_str()?.to_owned()))
    };
    read().ok_or_else(|| value("invalid_page_cursor"))
}

/// The cursor after the record with this order number and id.
pub(super) fn next_cursor(scope: &Json, order: i64, id: &str) -> String {
    let place = Json::map([
        ("scope", scope.clone()),
        ("sequence", Json::int(order)),
        ("id", Json::text(id)),
    ]);
    pyjson::base64(pyjson::encode(&place).as_bytes())
}

/// URL-safe base64 with padding. Stricter than `urlsafe_b64decode`, which
/// skips characters outside the alphabet; a cursor this program or the
/// reference wrote has none.
fn decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let body = text.trim_end_matches('=');
    if bytes.len() - body.len() > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let (mut held, mut bits) = (0u32, 0);
    for byte in body.bytes() {
        let six = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            // The reference maps the URL-safe pair onto the standard one
            // before decoding, so it reads both.
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        held = (held << 6) | u32::from(six);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Json {
        Json::List(vec![Json::text("task"), Json::text("par\u{e9}nt"), Json::Null])
    }
    fn coded(text: &str) -> String {
        pyjson::base64(text.as_bytes())
    }

    /// Values printed by the reference's `next_cursor` and `cursor_value`.
    #[test]
    fn a_cursor_is_the_reference_text_and_reads_back() {
        let cursor = next_cursor(&scope(), 5, "task_a");
        assert_eq!(
            cursor,
            "eyJpZCI6InRhc2tfYSIsInNjb3BlIjpbInRhc2siLCJwYXJcdTAwZTludCIsbnVsbF0sInNlcXVlbmNlIjo1fQ=="
        );
        assert_eq!(cursor_value(Some(&cursor), &scope()), Ok((5, "task_a".to_owned())));
        assert_eq!(cursor_value(None, &scope()), Ok((0, String::new())));
        // Key order and extra keys do not matter.
        let other = coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":7,"id":"b","x":1}"#);
        assert_eq!(cursor_value(Some(&other), &scope()), Ok((7, "b".to_owned())));
    }

    #[test]
    fn a_cursor_the_reference_refuses_is_refused() {
        let unpadded = coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":7,"id":"b","x":1}"#);
        for bad in [
            "!!".to_owned(),
            "e30".to_owned(),
            "e30=".to_owned(),
            unpadded.trim_end_matches('=').to_owned(),
            coded("not json"),
            coded(r#"[1]"#),
            coded(r#"{"scope":["x"],"sequence":1,"id":"a"}"#),
            coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":true,"id":"a"}"#),
            coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":-1,"id":"a"}"#),
            coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":1,"id":2}"#),
            coded(r#"{"scope":["task","par\u00e9nt",null],"sequence":1.0,"id":"a"}"#),
            coded(r#"{"scope":["task","par\u00e9nt",null],"id":"a"}"#),
        ] {
            assert_eq!(
                cursor_value(Some(&bad), &scope()),
                Err(value("invalid_page_cursor")),
                "{bad}"
            );
        }
        assert!(unpadded.ends_with('='));
        // The alphabet alone: a cursor that reads back, with one byte outside
        // it put in (the reference would skip that byte).
        let good = next_cursor(&scope(), 5, "task_a");
        for stray in ["\n", " ", "!"] {
            let mut bad = good.clone();
            bad.replace_range(4..5, stray);
            assert_eq!(cursor_value(Some(&bad), &scope()), Err(value("invalid_page_cursor")), "{stray:?}");
            let longer = format!("{}{stray}{}", &good[..4], &good[4..]);
            assert_eq!(cursor_value(Some(&longer), &scope()), Err(value("invalid_page_cursor")));
        }
        assert_eq!(
            cursor_value(Some(&format!("{good}=")), &scope()),
            Err(value("invalid_page_cursor"))
        );
        // Four spaces as a group keep the length right; still refused here.
        let spaced = format!("{}    {}", &good[..4], &good[4..]);
        assert_eq!(cursor_value(Some(&spaced), &scope()), Err(value("invalid_page_cursor")));
    }

    /// The reference maps `-` and `_` onto `+` and `/` before decoding, so
    /// it reads a cursor written with either pair.
    #[test]
    fn a_cursor_in_the_standard_alphabet_reads_the_same() {
        let wide = Json::List(vec![Json::text("task"), Json::text("o>?wner~~~"), Json::Null]);
        let cursor = next_cursor(&wide, 5, "task_a");
        assert!(cursor.contains('-') || cursor.contains('_'), "{cursor}");
        let standard = cursor.replace('-', "+").replace('_', "/");
        assert_eq!(cursor_value(Some(&standard), &wide), Ok((5, "task_a".to_owned())));
        assert_eq!(cursor_value(Some(&cursor), &wide), Ok((5, "task_a".to_owned())));
    }
}
