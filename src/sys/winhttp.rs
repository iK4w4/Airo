//! WinHTTP transport for the update check and download —
//! the only network requests Airo ever makes on its own.
//!
//! Discipline:
//! - WinHTTP, the OS stack, so TLS comes from Windows itself;
//!   no third-party HTTP code enters the tree. Sessions open
//!   with `WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY`, honoring the
//!   user's Windows Settings proxy and WPAD, falling back to
//!   `WINHTTP_ACCESS_TYPE_DEFAULT_PROXY` only if the automatic
//!   mode will not open.
//! - Every hop — the first URL and each redirect target — must
//!   pass `core::update::update_url_allowed` (https, port 443,
//!   exact GitHub host, no userinfo) BEFORE its request is
//!   made. Redirects are followed manually (WinHTTP's own
//!   following is switched off and the switch-off is verified,
//!   failing closed), at most [`MAX_REDIRECTS`] hops, and a
//!   redirect hop's body is never read.
//! - No cookie, no referer, no credential header is ever sent:
//!   caller headers naming one are refused outright, and
//!   WinHTTP's own cookie and authentication handling is
//!   switched off explicitly on every request.
//! - No decompression option is ever set: the byte counts and
//!   the checksum need the raw bytes exactly as sent.
//! - Error strings are short and plain: OS error codes and
//!   status numbers only, never a URL, never a header value.

use crate::core::update::{redirect_target, update_url_allowed};

/// Redirect hops followed before giving up.
const MAX_REDIRECTS: usize = 10;
/// Body chunks handed to a sink are at most this large, and
/// `should_stop` is consulted before every read.
const CHUNK_BYTES: usize = 64 * 1024;
/// Stall floor: a window this long delivering fewer than
/// [`STALL_MIN_BYTES`] aborts the transfer. The floor sits far
/// below any real link, so it can only trip on a drip.
const STALL_WINDOW_SECS: u64 = 60;
const STALL_MIN_BYTES: u64 = 1024;
/// A Location / header value longer than this is unusable.
const MAX_HEADER_CHARS: usize = 8192;

#[derive(Debug)]
pub enum FetchError {
    Stopped,
    Failed(String),
}

/// One finished request: the final hop's raw status, and its
/// Retry-After header when it carried one.
#[derive(Debug)]
pub struct FetchOutcome {
    pub status: u16,
    pub retry_after: Option<String>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_err(what: &str) -> String {
    use windows_sys::Win32::Foundation::GetLastError;
    // SAFETY: GetLastError is a thread-local read with no
    // preconditions; it is called immediately after the failed
    // WinHTTP call, before anything can reset it.
    let code = unsafe { GetLastError() };
    format!("{what} (winhttp error {code})")
}

/// A WinHTTP handle that closes itself. RAII keeps every exit
/// path leak-free, including the early `Stopped` returns.
struct WinHttpHandle(*mut std::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer is a live WinHTTP handle this
            // struct owns exclusively; it is closed exactly
            // once, here.
            unsafe {
                windows_sys::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

/// Split an allowlisted https URL into (host, path+query) for
/// WinHttpConnect/WinHttpOpenRequest. The caller has already
/// judged the URL; anything unexpected here is refused again.
fn split_allowed(url: &str) -> Option<(String, String)> {
    if !update_url_allowed(url) {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let rest = rest.split('#').next().unwrap_or("");
    let (authority, path) = match rest.find(['/', '?']) {
        Some(i) => {
            let tail = &rest[i..];
            if tail.starts_with('?') {
                (&rest[..i], format!("/{tail}"))
            } else {
                (&rest[..i], tail.to_string())
            }
        }
        None => (rest, "/".to_string()),
    };
    let host = authority
        .rsplit_once(':')
        .map(|(h, _)| h)
        .unwrap_or(authority);
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host.to_string(), path))
}

/// Caller headers are refused up front when they could carry
/// a credential or smuggle a second header. The update caller
/// passes only `Accept` / `X-GitHub-Api-Version`.
fn validate_headers(headers: &[(String, String)]) -> Result<(), FetchError> {
    const CREDENTIAL_HEADERS: [&str; 5] = [
        "cookie",
        "cookie2",
        "authorization",
        "proxy-authorization",
        "set-cookie",
    ];
    for (name, value) in headers {
        if name.is_empty() || name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(FetchError::Failed("invalid request header".into()));
        }
        if CREDENTIAL_HEADERS
            .iter()
            .any(|denied| name.eq_ignore_ascii_case(denied))
        {
            return Err(FetchError::Failed("credential header refused".into()));
        }
    }
    Ok(())
}

/// Read one response header by name (WINHTTP_QUERY_CUSTOM),
/// with the two-call sizing pattern. `None` when the header is
/// absent or unusably large.
fn query_header(request: &WinHttpHandle, name: &str) -> Option<String> {
    use windows_sys::Win32::Networking::WinHttp::{WinHttpQueryHeaders, WINHTTP_QUERY_CUSTOM};
    let name_w = wide(name);
    // SAFETY: every call below passes the live request handle
    // and the NUL-terminated name buffer, which outlives the
    // call; the sizing call's null buffer is the documented
    // pattern, and the fill call's buffer is sized from the
    // length the sizing call reported (in bytes).
    unsafe {
        let mut len: u32 = 0;
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CUSTOM,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
        );
        if len == 0 || (len as usize) / 2 > MAX_HEADER_CHARS {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CUSTOM,
            name_w.as_ptr(),
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut len,
            std::ptr::null_mut(),
        ) == 0
        {
            return None;
        }
        let text = String::from_utf16_lossy(&buf)
            .trim_end_matches('\0')
            .trim()
            .to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

/// One hop's response with its body NOT yet read. Field order
/// is drop order: the request handle closes before its
/// connect handle.
struct OpenResponse {
    status: u16,
    location: Option<String>,
    retry_after: Option<String>,
    request: WinHttpHandle,
    _connect: WinHttpHandle,
}

impl OpenResponse {
    /// Stream the body through `sink` in ≤ 64 KiB chunks,
    /// consulting `should_stop` before every read.
    fn stream(
        self,
        should_stop: &dyn Fn() -> bool,
        deadline: std::time::Instant,
        sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
    ) -> Result<(), FetchError> {
        use windows_sys::Win32::Networking::WinHttp::{WinHttpQueryDataAvailable, WinHttpReadData};
        let mut chunk = vec![0u8; CHUNK_BYTES];
        let mut window_start = std::time::Instant::now();
        let mut window_bytes: u64 = 0;
        // SAFETY: the request handle is live for the whole loop
        // (owned by `self`, dropped when this method returns);
        // the chunk buffer outlives each read.
        unsafe {
            loop {
                if should_stop() {
                    return Err(FetchError::Stopped);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(FetchError::Failed(
                        "the update request took too long and was stopped".into(),
                    ));
                }
                let mut avail: u32 = 0;
                if WinHttpQueryDataAvailable(self.request.0, &mut avail) == 0 {
                    return Err(FetchError::Failed(last_err(
                        "WinHttpQueryDataAvailable failed",
                    )));
                }
                if avail == 0 {
                    break;
                }
                let want = avail.min(chunk.len() as u32);
                let mut read: u32 = 0;
                if WinHttpReadData(
                    self.request.0,
                    chunk.as_mut_ptr() as *mut std::ffi::c_void,
                    want,
                    &mut read,
                ) == 0
                {
                    return Err(FetchError::Failed(last_err("WinHttpReadData failed")));
                }
                if read == 0 {
                    break;
                }
                if let Err(e) = sink(&chunk[..read as usize]) {
                    return Err(FetchError::Failed(e));
                }
                window_bytes = window_bytes.saturating_add(u64::from(read));
                if window_start.elapsed() >= std::time::Duration::from_secs(STALL_WINDOW_SECS) {
                    if window_bytes < STALL_MIN_BYTES {
                        return Err(FetchError::Failed(
                            "connection stalled (no useful progress)".into(),
                        ));
                    }
                    window_start = std::time::Instant::now();
                    window_bytes = 0;
                }
            }
        }
        Ok(())
    }
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Perform ONE GET (no redirect following, no body read) on
/// the shared session: connect + open request, automatic
/// redirects switched OFF, the caller's headers added, send +
/// receive, then capture status and the two headers judged.
fn open_request(
    session: &WinHttpHandle,
    url: &str,
    headers: &[(String, String)],
) -> Result<OpenResponse, FetchError> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let (host, path) =
        split_allowed(url).ok_or_else(|| FetchError::Failed("download host refused".into()))?;
    let host_w = wide(&host);
    let path_w = wide(&path);
    let verb_w = wide("GET");
    // SAFETY: every handle below is created by WinHTTP and
    // immediately owned by a WinHttpHandle (closed on drop);
    // all string pointers reference the NUL-terminated wide
    // buffers above, which outlive every call in this hop;
    // null optional parameters are the documented
    // "none/default" values.
    unsafe {
        let connect = WinHttpHandle(WinHttpConnect(session.0, host_w.as_ptr(), 443, 0));
        if connect.0.is_null() {
            return Err(FetchError::Failed(last_err("WinHttpConnect failed")));
        }
        let request = WinHttpHandle(WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(FetchError::Failed(last_err("WinHttpOpenRequest failed")));
        }
        // Redirects are followed manually: switch WinHTTP's own
        // following off on every request, and check the result.
        // Every per-hop protection depends on automatic
        // following actually being off; fail closed.
        let never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            &never as *const u32 as *const std::ffi::c_void,
            4,
        ) == 0
        {
            return Err(FetchError::Failed(last_err(
                "WinHttpSetOption(redirect policy) failed",
            )));
        }
        // Cookies and authentication off, explicitly: this
        // request carries no identity and must never pick one
        // up from a redirect hop's Set-Cookie or a 401.
        let disable: u32 = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
        if WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            &disable as *const u32 as *const std::ffi::c_void,
            4,
        ) == 0
        {
            return Err(FetchError::Failed(last_err(
                "WinHttpSetOption(disable cookies) failed",
            )));
        }
        for (name, value) in headers {
            let line = wide(&format!("{name}: {value}"));
            // The length is in characters excluding the NUL.
            let chars = (line.len() - 1) as u32;
            if WinHttpAddRequestHeaders(
                request.0,
                line.as_ptr(),
                chars,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            ) == 0
            {
                return Err(FetchError::Failed(last_err(
                    "WinHttpAddRequestHeaders failed",
                )));
            }
        }
        if WinHttpSendRequest(request.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
            return Err(FetchError::Failed(last_err("WinHttpSendRequest failed")));
        }
        if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
            return Err(FetchError::Failed(last_err(
                "WinHttpReceiveResponse failed",
            )));
        }
        let mut status: u32 = 0;
        let mut status_len: u32 = 4;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut std::ffi::c_void,
            &mut status_len,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(FetchError::Failed(last_err(
                "WinHttpQueryHeaders(status) failed",
            )));
        }
        let status = status as u16;
        let location = if is_redirect(status) {
            query_header(&request, "Location")
        } else {
            None
        };
        let retry_after = query_header(&request, "Retry-After");
        Ok(OpenResponse {
            status,
            location,
            retry_after,
            request,
            _connect: connect,
        })
    }
}

/// Open one WinHTTP session with Airo's identity and the
/// timeouts resolve 10 s, connect 15 s, send 10 s, receive
/// 10 s. The receive bound is also the worst cancel latency
/// inside a blocking WinHTTP call. No decompression option
/// is set, ever.
fn open_session() -> Result<WinHttpHandle, FetchError> {
    use windows_sys::Win32::Networking::WinHttp::*;
    let ua_w = wide(concat!("Airo/", env!("CARGO_PKG_VERSION")));
    // SAFETY: the agent string buffer outlives the call; null
    // proxy parameters are the documented "no explicit proxy"
    // values for both access types.
    let mut session = unsafe {
        WinHttpHandle(WinHttpOpen(
            ua_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ))
    };
    if session.0.is_null() {
        session = unsafe {
            WinHttpHandle(WinHttpOpen(
                ua_w.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            ))
        };
    }
    if session.0.is_null() {
        return Err(FetchError::Failed(last_err("WinHttpOpen failed")));
    }
    // SAFETY: the session handle is live (checked above) and
    // the timeout values are plain integers (milliseconds).
    // The result is checked: a session whose timeouts silently
    // did not apply could hang a worker far past the bounds.
    unsafe {
        if WinHttpSetTimeouts(session.0, 10_000, 15_000, 10_000, 10_000) == 0 {
            return Err(FetchError::Failed(last_err("WinHttpSetTimeouts failed")));
        }
    }
    Ok(session)
}

/// Fetch an allowlisted URL, following redirects manually
/// (cap [`MAX_REDIRECTS`], every target re-judged by the
/// allowlist before it is requested). The final hop's body
/// streams through `sink` only on a 200; any other status
/// surfaces raw for the caller to judge, its body unread.
/// `should_stop` is consulted before every hop and read.
pub fn fetch_allowed(
    url: &str,
    headers: &[(String, String)],
    should_stop: &dyn Fn() -> bool,
    deadline: std::time::Instant,
    sink: &mut dyn FnMut(&[u8]) -> Result<(), String>,
) -> Result<FetchOutcome, FetchError> {
    validate_headers(headers)?;
    if !update_url_allowed(url) {
        return Err(FetchError::Failed("download host refused".into()));
    }
    let session = open_session()?;
    let mut current = url.to_string();
    let mut hops = 0usize;
    loop {
        if should_stop() {
            return Err(FetchError::Stopped);
        }
        if std::time::Instant::now() >= deadline {
            return Err(FetchError::Failed(
                "the update request took too long and was stopped".into(),
            ));
        }
        if !update_url_allowed(&current) {
            return Err(FetchError::Failed("download host refused".into()));
        }
        let resp = open_request(&session, &current, headers)?;
        if is_redirect(resp.status) {
            let status = resp.status;
            let location = resp.location.clone();
            drop(resp);
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(FetchError::Failed("too many redirects".into()));
            }
            current = redirect_target(&current, location.as_deref().unwrap_or(""))
                .ok_or_else(|| {
                    FetchError::Failed(format!(
                        "GitHub redirected the update request somewhere Airo will not follow (HTTP {status})"
                    ))
                })?;
            continue;
        }
        let outcome = FetchOutcome {
            status: resp.status,
            retry_after: resp.retry_after.clone(),
        };
        if resp.status == 200 {
            resp.stream(should_stop, deadline, sink)?;
        }
        return Ok(outcome);
    }
}
