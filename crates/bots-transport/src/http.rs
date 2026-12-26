//! Blocking JSON POST over the system libcurl.
use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::time::Duration;

/// Where requests go. Only these two kinds exist, so a credential can reach nothing
/// else: the provider's own HTTPS origin, or a fake on this machine's loopback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    /// `https://<host>` with certificate and host name checks.
    Provider(&'static str),
    /// `http://127.0.0.1:<port>`. Every connection is forced to that address.
    Loopback(u16),
    /// `https://127.0.0.1:<port>` with full checks, to prove a wrongly signed
    /// certificate is refused. The system trust store decides.
    LoopbackTls(u16),
}
impl Origin {
    pub(crate) fn base(&self) -> String {
        match self {
            Self::Provider(host) => format!("https://{host}"),
            Self::Loopback(port) => format!("http://127.0.0.1:{port}"),
            Self::LoopbackTls(port) => format!("https://127.0.0.1:{port}"),
        }
    }
    fn connect_to(&self) -> Option<String> {
        match self {
            Self::Loopback(port) => Some(format!("::127.0.0.1:{port}")),
            _ => None,
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}
/// Why no complete response arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// No request byte left this process: the provider cannot have acted.
    NotSent,
    /// The request may have reached the provider.
    Unknown,
}
/// The largest response body accepted.
const LIMIT: usize = 8 << 20;
struct Transfer {
    body: Vec<u8>,
    overflow: bool,
}
unsafe extern "C" {
    fn bots_http_init() -> c_int;
    fn bots_http_post(
        url: *const c_char,
        connect_to: *const c_char,
        body: *const c_char,
        timeout: c_long,
        status: *mut c_long,
        sent: *mut c_int,
        ctx: *mut c_void,
    ) -> c_int;
}
#[unsafe(no_mangle)]
unsafe extern "C" fn bots_http_write(
    ptr: *mut u8,
    size: usize,
    n: usize,
    ctx: *mut c_void,
) -> usize {
    let Some(len) = size.checked_mul(n) else {
        return 0;
    };
    // SAFETY: libcurl calls this serially during bots_http_post with len readable bytes.
    let transfer = unsafe { &mut *ctx.cast::<Transfer>() };
    if transfer.body.len().saturating_add(len) > LIMIT {
        transfer.overflow = true;
        return 0;
    }
    if len > 0 {
        transfer
            .body
            .extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
    }
    len
}
/// POST `body` to `origin` + `path`. The path may hold a credential, so it never
/// appears in an error or a log.
pub(crate) fn post(
    origin: &Origin,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<Response, Failure> {
    static INIT: std::sync::OnceLock<c_int> = std::sync::OnceLock::new();
    if *INIT.get_or_init(|| unsafe { bots_http_init() }) != 0 {
        return Err(Failure::NotSent);
    }
    let url = CString::new(format!("{}{path}", origin.base())).map_err(|_| Failure::NotSent)?;
    let route = origin
        .connect_to()
        .map(CString::new)
        .transpose()
        .map_err(|_| Failure::NotSent)?;
    let body = CString::new(body).map_err(|_| Failure::NotSent)?;
    let mut transfer = Transfer {
        body: Vec::new(),
        overflow: false,
    };
    let (mut status, mut sent): (c_long, c_int) = (0, 0);
    // SAFETY: every pointer outlives the synchronous transfer.
    let result = unsafe {
        bots_http_post(
            url.as_ptr(),
            route.as_ref().map_or(std::ptr::null(), |r| r.as_ptr()),
            body.as_ptr(),
            timeout.as_secs().clamp(1, 600) as c_long,
            &mut status,
            &mut sent,
            (&mut transfer as *mut Transfer).cast(),
        )
    };
    if result != 0 || transfer.overflow || !(100..=599).contains(&status) {
        return Err(if sent == 0 {
            Failure::NotSent
        } else {
            Failure::Unknown
        });
    }
    Ok(Response {
        status: status as u16,
        body: transfer.body,
    })
}
