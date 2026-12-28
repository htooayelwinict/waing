//! Authenticated GET/POST using the same system libcurl as Telegram.
//! Providers check their own origin at construction. Request paths cannot
//! replace the authority and a fresh easy handle never replays a stale connection.
use crate::{Failure, Origin, PollError};
use serde_json::Value;
use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::ptr::null_mut;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Only known protocol codes, never response bodies or request URLs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendDetail {
    Refused(u16),
    ProviderCode(&'static str),
    RateLimited(Duration),
}

pub(crate) struct Response {
    pub status: u16,
    pub json: Value,
    pub etag: Option<String>,
    pub retry_after: Option<Duration>,
}

impl Response {
    pub fn poll_error(&self) -> Option<PollError> {
        match self.status {
            200..=299 => None,
            401 => Some(PollError::Unauthorized),
            409 => Some(PollError::Conflict),
            429 => Some(PollError::RateLimited(
                self.retry_after.unwrap_or(Duration::from_secs(1)),
            )),
            403 if self.retry_after.is_some() => self.retry_after.map(PollError::RateLimited),
            _ => Some(PollError::Unavailable),
        }
    }
    pub fn detail(&self) -> Option<SendDetail> {
        if let Some(PollError::RateLimited(d)) = self.poll_error() {
            Some(SendDetail::RateLimited(d))
        } else if (400..500).contains(&self.status) {
            Some(SendDetail::Refused(self.status))
        } else {
            None
        }
    }
}

pub(crate) fn allowed(origin: &Origin, official: &str) -> bool {
    match origin {
        Origin::Provider(host) => *host == official,
        _ => true,
    }
}
pub fn encode(raw: &str) -> String {
    let mut out = String::new();
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char)
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}
pub fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// RFC3339 provider timestamps at the precision of Inbound.
pub fn timestamp(s: &str) -> Option<i64> {
    if !(20..=64).contains(&s.len()) || !s.is_ascii() {
        return None;
    }
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let y = number(&s[..4])?;
    let m = number(&s[5..7])?;
    let day = number(&s[8..10])?;
    let h = number(&s[11..13])?;
    let min = number(&s[14..16])?;
    let sec = number(&s[17..19])?;
    if &s[4..5] != "-"
        || &s[7..8] != "-"
        || &s[10..11] != "T"
        || &s[13..14] != ":"
        || &s[16..17] != ":"
        || y == 0
        || h > 23
        || min > 59
        || sec > 59
    {
        return None;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let months = [
        31,
        28 + i64::from(leap),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    if !(1..=12).contains(&m) || !(1..=months[m as usize - 1]).contains(&day) {
        return None;
    }
    let mut zone = &s[19..];
    if let Some(rest) = zone.strip_prefix('.') {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        zone = &rest[digits..];
    }
    let offset = if zone == "Z" {
        0
    } else {
        if zone.len() != 6 || &zone[3..4] != ":" {
            return None;
        }
        let oh = number(&zone[1..3])?;
        let om = number(&zone[4..])?;
        if oh > 23 || om > 59 {
            return None;
        }
        let sign = match &zone[..1] {
            "+" => 1,
            "-" => -1,
            _ => return None,
        };
        sign * (oh * 3600 + om * 60)
    };
    let before = |year: i64| {
        let n = year - 1;
        365 * n + n / 4 - n / 100 + n / 400
    };
    let days = before(y) - before(1970) + months[..m as usize - 1].iter().sum::<i64>() + day - 1;
    Some(days * 86400 + h * 3600 + min * 60 + sec - offset)
}

// Stable libcurl ABI from curl/curl.h. CURLOPT_LONG is 0 + index, pointers
// 10000 + index, callbacks 20000 + index. CURLINFO_LONG is 0x200000.
unsafe extern "C" {
    fn bots_http_init() -> c_int;
    fn curl_easy_init() -> *mut c_void;
    fn curl_easy_cleanup(handle: *mut c_void);
    fn curl_easy_setopt(handle: *mut c_void, option: c_int, ...) -> c_int;
    fn curl_easy_perform(handle: *mut c_void) -> c_int;
    fn curl_easy_getinfo(handle: *mut c_void, info: c_int, ...) -> c_int;
    fn curl_slist_append(list: *mut c_void, header: *const c_char) -> *mut c_void;
    fn curl_slist_free_all(list: *mut c_void);
}
struct Handle {
    easy: *mut c_void,
    headers: *mut c_void,
}
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the easy handle and list are uniquely owned until cleanup.
        unsafe {
            curl_easy_cleanup(self.easy);
            curl_slist_free_all(self.headers)
        }
    }
}
struct Buffer {
    bytes: Vec<u8>,
    limit: usize,
}
unsafe extern "C" fn collect(ptr: *mut c_char, size: usize, n: usize, ctx: *mut c_void) -> usize {
    let Some(len) = size.checked_mul(n) else {
        return 0;
    };
    // SAFETY: these buffers live through easy_cleanup. Callbacks are serial.
    let buf = unsafe { &mut *ctx.cast::<Buffer>() };
    if len == 0 || len > buf.limit - buf.bytes.len() {
        return 0;
    }
    buf.bytes
        .extend_from_slice(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) });
    len
}

pub(crate) fn request(
    origin: &Origin,
    path: &str,
    authorization: &str,
    etag: Option<&str>,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Response, Failure> {
    send_request(origin,path,authorization,etag,body,timeout,false)
}

/// Only the Composio adapter uses project-key auth. Other providers retain
/// their ordinary Authorization header and cannot choose a header name.
pub(crate) fn project_read(origin:&Origin,path:&str,key:&str)->Result<Response,Failure>{
    if !allowed(origin,"backend.composio.dev") || !path.starts_with("/api/v3.1/") || key.is_empty(){
        return Err(Failure::NotSent);
    }
    send_request(origin,path,key,None,None,Duration::from_secs(20),true)
}

fn send_request(origin:&Origin,path:&str,authorization:&str,etag:Option<&str>,
    body:Option<&Value>,timeout:Duration,project_key:bool)->Result<Response,Failure>{
    let payload = body.map(Value::to_string);
    let (status,data,headers) = exchange(origin,path,authorization,etag,
        payload.as_deref().map(str::as_bytes),timeout,project_key,None,
        "application/json",None,false)?;
    let raw = String::from_utf8_lossy(&headers.bytes);
    let field = |name: &str| {
        raw.lines()
            .rev()
            .take_while(|line| !line.starts_with("HTTP/"))
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case(name).then(|| v.trim())
            })
    };
    let seconds = field("retry-after")
        .or_else(|| field("x-ogw-ratelimit-reset"))
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| {
            if field("x-ratelimit-remaining")? != "0" {
                return None;
            }
            let epoch = field("x-ratelimit-reset")?.parse::<i64>().ok()?;
            Some(epoch.saturating_sub(unix_time()).max(1) as u64)
        });
    Ok(Response {
        status: status as u16,
        json: serde_json::from_slice(&data.bytes).unwrap_or(Value::Null),
        etag: field("etag").map(str::to_owned),
        retry_after: seconds.map(|s| Duration::from_secs(s.clamp(1, 86400))),
    })
}

pub(crate) fn workspace_exchange(origin:&Origin,path:&str,authorization:&str,
    method:&str,body:Option<&[u8]>,content_type:&str,drive_key:Option<&str>,media:bool)
    ->Result<(u16,Vec<u8>),Failure>
{
    let verb = match method {
        "GET" if body.is_none() => c"GET",
        "POST" => c"POST",
        "PUT" => c"PUT",
        "PATCH" => c"PATCH",
        "DELETE" if body.is_none() => c"DELETE",
        _ => return Err(Failure::NotSent),
    };
    if body.is_some_and(|b| b.len()>8<<20) ||
        !content_type.bytes().all(|b| b.is_ascii_graphic() || b==b' ') ||
        drive_key.is_some_and(|s| s.len()>4096 || !s.bytes().all(|b|
            b.is_ascii_alphanumeric() || b"_-/.".contains(&b))) {
        return Err(Failure::NotSent);
    }
    let (status,data,_) = exchange(origin,path,authorization,None,body,Duration::from_secs(15),
        false,Some(verb),content_type,drive_key,media)?;
    Ok((status as u16,data.bytes))
}

fn exchange(origin:&Origin,path:&str,authorization:&str,etag:Option<&str>,
    payload:Option<&[u8]>,timeout:Duration,project_key:bool,method:Option<&std::ffi::CStr>,
    content_type:&str,drive_key:Option<&str>,media:bool)
    ->Result<(c_long,Buffer,Buffer),Failure>
{
    use Failure::{NotSent, Unknown};
    static INIT: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();
    if !path.starts_with('/')
        || path.len() > 16384
        || !path.bytes().all(|b| b.is_ascii_graphic())
        || [authorization, etag.unwrap_or_default()]
            .iter()
            .any(|v| v.len() > 16384 || v.bytes().any(|b| b.is_ascii_control()))
        || *INIT.get_or_init(|| unsafe { bots_http_init() }) != 0
    {
        return Err(NotSent);
    }
    let url = CString::new(format!("{}{path}", origin.base())).map_err(|_| NotSent)?;
    let mut data = Buffer {
        bytes: Vec::new(),
        limit: 8 << 20,
    };
    let mut headers = Buffer {
        bytes: Vec::new(),
        limit: 64 << 10,
    };
    let mut status: c_long = 0;
    // SAFETY: all setopt arguments have their curl.h types, and all borrowed
    // buffers, including POSTFIELDS, outlive the synchronous easy handle.
    unsafe {
        let easy = curl_easy_init();
        if easy.is_null() {
            return Err(NotSent);
        }
        let mut handle = Handle {
            easy,
            headers: null_mut(),
        };
        let mut append = |s: &str| -> Result<(), Failure> {
            let s = CString::new(s).map_err(|_| NotSent)?;
            let next = curl_slist_append(handle.headers, s.as_ptr());
            if next.is_null() {
                return Err(NotSent);
            }
            handle.headers = next;
            Ok(())
        };
        append(&format!("Content-Type: {content_type}"))?;
        if let Some(key) = drive_key {
            append(&format!("X-Goog-Drive-Resource-Keys: {key}"))?;
        }
        append(if media { "Accept: */*" } else { "Accept: application/json" })?;
        append("Expect:")?;
        if path == "/callback/ws/endpoint" {
            append("locale: zh")?;
        }
        if project_key {
            append(&format!("x-api-key: {authorization}"))?;
        } else if !authorization.is_empty() {
            append(&format!("Authorization: {authorization}"))?;
        }
        if let Some(tag) = etag {
            append(&format!("If-None-Match: {tag}"))?;
        }
        macro_rules! set {
            ($option:expr,$value:expr) => {
                if curl_easy_setopt(easy, $option, $value) != 0 {
                    return Err(NotSent);
                }
            };
        }
        set!(10002, url.as_ptr());
        set!(10004, c"".as_ptr()); // proxy disabled
        set!(10018, c"Waing".as_ptr());
        set!(10023, handle.headers);
        set!(51, 0 as c_long); // NETRC_IGNORED
        set!(52, 0 as c_long); // FOLLOWLOCATION
        set!(84, 2 as c_long); // HTTP/1.1
        set!(99, 1 as c_long); // NOSIGNAL
        set!(155, timeout.as_millis().clamp(1, 600000) as c_long);
        set!(156, 10000 as c_long);
        set!(
            10318,
            if matches!(origin, Origin::Loopback(_)) {
                c"http".as_ptr()
            } else {
                c"https".as_ptr()
            }
        );
        if let Some(verb) = method {
            set!(10036, verb.as_ptr()); // CURLOPT_CUSTOMREQUEST
        }
        if let Some(b) = payload {
            set!(60, c_long::try_from(b.len()).map_err(|_| NotSent)?);
            set!(10015, b.as_ptr().cast::<c_char>());
        }
        set!(10001, (&raw mut data).cast::<c_void>());
        set!(10029, (&raw mut headers).cast::<c_void>());
        let callback: unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize =
            collect;
        set!(20011, callback);
        set!(20079, callback);
        let result = curl_easy_perform(easy);
        if result != 0 {
            // DNS, connect and TLS certificate errors precede HTTP. Any
            // ambiguous failure (even a partial write or timeout) stays unknown.
            return Err(match result {
                1 | 2 | 3 | 5 | 6 | 7 | 60 => NotSent,
                _ => Unknown,
            });
        }
        if curl_easy_getinfo(easy, 0x200002, &raw mut status) != 0 || !(100..=599).contains(&status)
        {
            return Err(Unknown);
        }
    }
    Ok((status,data,headers))
}
