//! Pinned `WinHTTP` client and streaming download limits.

use std::ffi::c_void;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::w;
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_DISABLE_AUTHENTICATION,
    WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
    WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
};

use super::url::PinnedHttpsUrl;

const MAX_REDIRECTS: usize = 5;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const TIMEOUT_RESOLVE_MS: i32 = 10_000;
const TIMEOUT_CONNECT_MS: i32 = 10_000;
const TIMEOUT_SEND_MS: i32 = 15_000;
const TIMEOUT_RECEIVE_MS: i32 = 30_000;

/// Build the minimal, identifier-free `User-Agent` header value (`Synk/<version>`).
pub(crate) fn generic_user_agent(version: &str) -> String {
    format!("Synk/{version}")
}

/// Single HTTP response returned by [`HttpTransport::get`].
pub(crate) struct HttpResponse {
    pub status: u16,
    pub location: Option<String>,
    pub content_length: Option<u64>,
    pub body: Box<dyn Read + Send>,
}

/// Network transport seam (real [`WinHttpTransport`] in production; scripted mocks in tests).
pub(crate) trait HttpTransport: Send + Sync {
    fn get(
        &self,
        url: &PinnedHttpsUrl,
        user_agent: &str,
        accept: Option<&str>,
    ) -> Result<HttpResponse, String>;
}

/// Follow up to [`MAX_REDIRECTS`] pinned HTTPS redirects and return the validated `200 OK`
/// response.
fn open_pinned_stream(
    transport: &dyn HttpTransport,
    initial_url: &PinnedHttpsUrl,
    user_agent: &str,
    accept: Option<&str>,
) -> Result<HttpResponse, String> {
    let mut url = initial_url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let resp = transport.get(&url, user_agent, accept)?;
        match resp.status {
            200 => return Ok(resp),
            301 | 302 | 303 | 307 | 308 => {
                let loc = resp
                    .location
                    .as_deref()
                    .ok_or_else(|| format!("redirect {} missing Location header", resp.status))?;
                url = url.resolve_redirect(loc)?;
            }
            other => return Err(format!("unexpected HTTP status {other} from {}", url.host)),
        }
    }
    Err(format!("too many redirects (> {MAX_REDIRECTS})"))
}

/// Download UTF-8 text up to `max_bytes`, validating redirects and exact `Content-Length` if given.
pub(crate) fn fetch_text_limited(
    transport: &dyn HttpTransport,
    url: &PinnedHttpsUrl,
    user_agent: &str,
    accept: Option<&str>,
    max_bytes: u64,
) -> Result<String, String> {
    let mut buf = Vec::new();
    let written = download_to_writer(
        transport,
        url,
        user_agent,
        accept,
        max_bytes,
        None,
        &mut buf,
        |_, _| {},
    )?;
    if written == 0 {
        return Err("empty HTTP response body".to_owned());
    }
    String::from_utf8(buf).map_err(|_| "HTTP response was not valid UTF-8".to_owned())
}

/// Stream a binary download into `writer`, enforcing `max_bytes`, `Content-Length`, and
/// `expected_size` (catching both oversized payloads and truncated transfers).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit limits and progress hook keep the download seam testable"
)]
pub(crate) fn download_to_writer(
    transport: &dyn HttpTransport,
    url: &PinnedHttpsUrl,
    user_agent: &str,
    accept: Option<&str>,
    max_bytes: u64,
    expected_size: Option<u64>,
    writer: &mut dyn Write,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    let mut resp = open_pinned_stream(transport, url, user_agent, accept)?;
    if let Some(len) = resp.content_length {
        if len == 0 || len > max_bytes {
            return Err(format!(
                "download Content-Length {len} is outside 1..={max_bytes}"
            ));
        }
        if let Some(expected) = expected_size {
            if len != expected {
                return Err(format!(
                    "download Content-Length {len} does not match expected asset size {expected}"
                ));
            }
        }
    }

    let total_hint = resp.content_length.or(expected_size);
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut written = 0u64;
    loop {
        let n = resp
            .body
            .read(&mut buf)
            .map_err(|err| format!("download read failed: {err}"))?;
        if n == 0 {
            break;
        }
        let next = written
            .checked_add(n as u64)
            .ok_or_else(|| "download size overflow".to_owned())?;
        if next > max_bytes {
            return Err(format!("download exceeded {max_bytes}-byte limit"));
        }
        if let Some(len) = resp.content_length {
            if next > len {
                return Err(format!(
                    "download exceeded declared Content-Length ({len} bytes)"
                ));
            }
        }
        writer
            .write_all(&buf[..n])
            .map_err(|err| format!("failed to write downloaded update: {err}"))?;
        written = next;
        on_progress(written, total_hint);
    }

    if written == 0 {
        return Err("downloaded file was empty".to_owned());
    }
    if let Some(len) = resp.content_length {
        if written != len {
            return Err(format!(
                "truncated download: received {written} of {len} bytes"
            ));
        }
    }
    if let Some(expected) = expected_size {
        if written != expected {
            return Err(format!(
                "truncated download: received {written} of expected {expected} bytes"
            ));
        }
    }
    writer
        .flush()
        .map_err(|err| format!("failed to flush downloaded update: {err}"))?;
    Ok(written)
}

/// Production Windows HTTPS transport backed by `winhttp.dll`.
pub(crate) struct WinHttpTransport;

struct WinHttpHandle(*mut c_void);

// SAFETY: WinHTTP handles are closed once on drop and never shared concurrently across threads.
unsafe impl Send for WinHttpHandle {}

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned WinHTTP HINTERNET handle.
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

struct WinHttpReader {
    // Field drop order matters: request -> connect -> session.
    request: WinHttpHandle,
    _connect: WinHttpHandle,
    _session: WinHttpHandle,
}

impl Read for WinHttpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let want = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        let mut read = 0u32;
        // SAFETY: `self.request.0` is an open WinHTTP request handle after `WinHttpReceiveResponse`,
        // `buf` holds at least `want` writable bytes, and `read` receives the count.
        let ok = unsafe {
            WinHttpReadData(self.request.0, buf.as_mut_ptr().cast(), want, &raw mut read)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(read as usize)
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn query_status_code(request: *mut c_void) -> Result<u16, String> {
    let mut status = 0u32;
    let mut len = u32::try_from(size_of::<u32>()).unwrap_or(4);
    // SAFETY: `status` is a live `u32` and `len` is initialized to its byte size.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &raw mut len,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(format!(
            "WinHttpQueryHeaders(STATUS_CODE) failed: {}",
            io::Error::last_os_error()
        ));
    }
    u16::try_from(status).map_err(|_| format!("invalid HTTP status {status}"))
}

fn query_header_string(request: *mut c_void, query: u32) -> Option<String> {
    let mut bytes = 0u32;
    // SAFETY: probing header size with null buffer is documented by WinHTTP.
    unsafe {
        WinHttpQueryHeaders(
            request,
            query,
            null(),
            null_mut(),
            &raw mut bytes,
            null_mut(),
        )
    };
    let err = io::Error::last_os_error().raw_os_error();
    if err != i32::try_from(ERROR_INSUFFICIENT_BUFFER).ok() || bytes < 2 {
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let mut cap = u32::try_from(buf.len() * 2).ok()?;
    // SAFETY: `buf` is a live allocation of `cap` bytes.
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            query,
            null(),
            buf.as_mut_ptr().cast(),
            &raw mut cap,
            null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let units = (cap as usize / 2).min(buf.len());
    let len = buf[..units].iter().position(|&c| c == 0).unwrap_or(units);
    Some(String::from_utf16_lossy(&buf[..len]))
}

impl HttpTransport for WinHttpTransport {
    fn get(
        &self,
        url: &PinnedHttpsUrl,
        user_agent: &str,
        accept: Option<&str>,
    ) -> Result<HttpResponse, String> {
        let ua = to_wide_null(user_agent);
        // SAFETY: `ua` is NUL-terminated UTF-16; WinHTTP uses automatic system proxy with synchronous I/O.
        let session_raw = unsafe {
            WinHttpOpen(
                ua.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            )
        };
        if session_raw.is_null() {
            return Err(format!(
                "WinHttpOpen failed: {}",
                io::Error::last_os_error()
            ));
        }
        let session = WinHttpHandle(session_raw);

        // SAFETY: `session.0` is an open WinHTTP session handle.
        let _ = unsafe {
            WinHttpSetTimeouts(
                session.0,
                TIMEOUT_RESOLVE_MS,
                TIMEOUT_CONNECT_MS,
                TIMEOUT_SEND_MS,
                TIMEOUT_RECEIVE_MS,
            )
        };

        let host = to_wide_null(&url.host);
        // SAFETY: `session.0` is open and `host` is NUL-terminated; port is pinned to 443.
        let connect_raw = unsafe { WinHttpConnect(session.0, host.as_ptr(), 443, 0) };
        if connect_raw.is_null() {
            return Err(format!(
                "WinHttpConnect failed: {}",
                io::Error::last_os_error()
            ));
        }
        let connect = WinHttpHandle(connect_raw);

        let path = to_wide_null(&url.path_and_query);
        // SAFETY: `connect.0` is open; `GET` and `path` are NUL-terminated; `WINHTTP_FLAG_SECURE` enforces TLS.
        let request_raw = unsafe {
            WinHttpOpenRequest(
                connect.0,
                w!("GET"),
                path.as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if request_raw.is_null() {
            return Err(format!(
                "WinHttpOpenRequest failed: {}",
                io::Error::last_os_error()
            ));
        }
        let request = WinHttpHandle(request_raw);

        // Disable cookies, automatic auth (NTLM/Negotiate), and automatic redirects so every hop
        // is validated against our GitHub host allowlist before connecting.
        let disable =
            WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_AUTHENTICATION;
        // SAFETY: `request.0` is open and `disable` is a valid 4-byte bitmask.
        let opt_ok = unsafe {
            WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&raw const disable).cast(),
                u32::try_from(size_of::<u32>()).unwrap_or(4),
            )
        };
        if opt_ok == 0 {
            return Err(format!(
                "WinHttpSetOption(DISABLE_FEATURE) failed: {}",
                io::Error::last_os_error()
            ));
        }

        let headers_wide = accept.map(|a| to_wide_null(&format!("Accept: {a}\r\n")));
        let (hdr_ptr, hdr_len) = match &headers_wide {
            Some(w) => (w.as_ptr(), u32::MAX),
            None => (null(), 0),
        };
        // SAFETY: `request.0` is open; `hdr_ptr` is either null or NUL-terminated UTF-16.
        let sent = unsafe { WinHttpSendRequest(request.0, hdr_ptr, hdr_len, null(), 0, 0, 0) };
        if sent == 0 {
            return Err(format!(
                "WinHttpSendRequest failed: {}",
                io::Error::last_os_error()
            ));
        }
        // SAFETY: `request.0` sent a request successfully.
        let recv = unsafe { WinHttpReceiveResponse(request.0, null_mut()) };
        if recv == 0 {
            return Err(format!(
                "WinHttpReceiveResponse failed: {}",
                io::Error::last_os_error()
            ));
        }

        let status = query_status_code(request.0)?;
        let location = query_header_string(request.0, WINHTTP_QUERY_LOCATION);
        let content_length = query_header_string(request.0, WINHTTP_QUERY_CONTENT_LENGTH)
            .and_then(|s| s.trim().parse::<u64>().ok());

        Ok(HttpResponse {
            status,
            location,
            content_length,
            body: Box::new(WinHttpReader {
                request,
                _connect: connect,
                _session: session,
            }),
        })
    }
}
