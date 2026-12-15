//! The release check, download, signature check, and installer handoff that
//! `@tauri-apps/plugin-updater` performed (tauri-plugin-updater 2.10). Uses
//! Windows' native WinHTTP stack (system TLS 1.3, root store, and proxy) so
//! the binary carries zero bundled TLS/ICU crates.

use std::ffi::c_void;
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    URL_COMPONENTS, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_ADDREQ_FLAG_ADD, WINHTTP_ADDREQ_FLAG_REPLACE, WINHTTP_FLAG_REFRESH,
    WINHTTP_FLAG_SECURE, WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_QUERY_CONTENT_LENGTH,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpAddRequestHeaders,
    WinHttpCloseHandle, WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts,
};
use windows::core::{PCWSTR, PWSTR, w};

// WinHTTP `INTERNET_SCHEME` values from `winhttp.h`.
const SCHEME_HTTP: i32 = 1;
const SCHEME_HTTPS: i32 = 2;

/// The public channel. A test build can point at a local channel with its own
/// key: both overrides are fixed at compile time (`PRISM_UPDATE_ENDPOINT`,
/// `PRISM_UPDATE_PUBKEY`), so a release build cannot be redirected at runtime.
const ENDPOINT: &str = match option_env!("PRISM_UPDATE_ENDPOINT") {
    Some(endpoint) => endpoint,
    None => "https://github.com/Hi9841/Prism/releases/latest/download/latest.json",
};
const PUBKEY: &str = match option_env!("PRISM_UPDATE_PUBKEY") {
    Some(key) => key,
    None => "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEZFQzE1QzM0MjE1OThDMDUKUldRRmpGa2hORnpCL29ldEQyYmRRa3VVTGFoSGhsNmVvdGtVS04wSHUzcm9EUGJ6OFVWVCtGMWgK",
};
const TARGET: &str = "windows-x86_64-nsis";
const USER_AGENT: &str = concat!("prism/", env!("CARGO_PKG_VERSION"));
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INSTALLER_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Update {
    pub version: String,
    url: String,
    signature: String,
}

#[derive(Deserialize)]
struct Platform {
    url: String,
    signature: String,
}

#[derive(Deserialize)]
struct Release {
    #[serde(alias = "name")]
    version: String,
    platforms: Option<std::collections::HashMap<String, Platform>>,
    url: Option<String>,
    signature: Option<String>,
}

struct WinHttpHandle(*mut c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: handle was returned by a WinHttp* constructor and has not been closed.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

struct CrackedUrl {
    host: Vec<u16>,
    path_and_query: Vec<u16>,
    port: u16,
    https: bool,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn last_winhttp_error(action: &str) -> String {
    let code = unsafe { GetLastError().0 };
    format!("{action} failed (WinHTTP error {code})")
}

fn crack_url(url: &str) -> Result<CrackedUrl, String> {
    let wide = to_wide(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 2048];
    let mut extra_buf = vec![0u16; 2048];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        ..Default::default()
    };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `comps` points to valid writable buffers.
    unsafe { WinHttpCrackUrl(&wide[..wide.len() - 1], 0, &mut comps) }
        .map_err(|_| last_winhttp_error("parse update URL"))?;

    let https = match comps.nScheme.0 {
        SCHEME_HTTPS => true,
        SCHEME_HTTP => false,
        _ => return Err("unsupported update URL scheme".into()),
    };
    let host_len = comps.dwHostNameLength as usize;
    if host_len == 0 {
        return Err("update URL has no host".into());
    }
    let mut host = host_buf[..host_len].to_vec();
    host.push(0);

    let path_len = comps.dwUrlPathLength as usize;
    let extra_len = comps.dwExtraInfoLength as usize;
    let mut path_and_query = Vec::with_capacity(path_len + extra_len + 2);
    if path_len == 0 {
        path_and_query.push(u16::from(b'/'));
    } else {
        path_and_query.extend_from_slice(&path_buf[..path_len]);
    }
    if extra_len > 0 {
        path_and_query.extend_from_slice(&extra_buf[..extra_len]);
    }
    path_and_query.push(0);

    Ok(CrackedUrl {
        host,
        path_and_query,
        port: comps.nPort,
        https,
    })
}

struct WinHttpResponse {
    _session: WinHttpHandle,
    _connect: WinHttpHandle,
    request: WinHttpHandle,
    status: u32,
    content_length: Option<u64>,
}

fn winhttp_get(url: &str, timeout: Duration, accept: &str, no_cache: bool) -> Result<WinHttpResponse, String> {
    let cracked = crack_url(url)?;
    let user_agent = to_wide(USER_AGENT);
    // SAFETY: valid NUL-terminated user-agent string; automatic proxy falls back to default proxy.
    let session_raw = unsafe {
        let h = WinHttpOpen(
            PCWSTR(user_agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        );
        if h.is_null() {
            WinHttpOpen(
                PCWSTR(user_agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        } else {
            h
        }
    };
    if session_raw.is_null() {
        return Err(last_winhttp_error("open WinHTTP session"));
    }
    let session = WinHttpHandle(session_raw);

    let ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: valid open session handle.
    unsafe { WinHttpSetTimeouts(session.0, ms, ms, ms, ms) }
        .map_err(|_| last_winhttp_error("set WinHTTP timeouts"))?;

    // SAFETY: valid session handle and NUL-terminated host string.
    let connect_raw = unsafe { WinHttpConnect(session.0, PCWSTR(cracked.host.as_ptr()), cracked.port, 0) };
    if connect_raw.is_null() {
        return Err(last_winhttp_error("connect to update host"));
    }
    let connect = WinHttpHandle(connect_raw);

    let mut flags = WINHTTP_OPEN_REQUEST_FLAGS(0);
    if cracked.https {
        flags |= WINHTTP_FLAG_SECURE;
    }
    if no_cache {
        flags |= WINHTTP_FLAG_REFRESH;
    }
    // SAFETY: valid connect handle and NUL-terminated verb/object path.
    let request_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            PCWSTR(cracked.path_and_query.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    };
    if request_raw.is_null() {
        return Err(last_winhttp_error("open update request"));
    }
    let request = WinHttpHandle(request_raw);

    let headers = if no_cache {
        format!("Accept: {accept}\r\nCache-Control: no-cache\r\nPragma: no-cache\r\n")
    } else {
        format!("Accept: {accept}\r\n")
    };
    let headers_w: Vec<u16> = headers.encode_utf16().collect();
    // SAFETY: valid request handle and UTF-16 headers slice.
    unsafe {
        WinHttpAddRequestHeaders(
            request.0,
            &headers_w,
            WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
        )
    }
    .map_err(|_| last_winhttp_error("set update request headers"))?;

    // SAFETY: valid request handle; GET has no body.
    unsafe { WinHttpSendRequest(request.0, None, None, 0, 0, 0) }
        .map_err(|_| last_winhttp_error("send update request"))?;

    // SAFETY: valid sent request handle.
    unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) }
        .map_err(|_| last_winhttp_error("receive update response"))?;

    let mut status = 0u32;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    // SAFETY: valid request handle and sized output `u32` for `WINHTTP_QUERY_FLAG_NUMBER`.
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast::<c_void>()),
            &mut status_len,
            std::ptr::null_mut(),
        )
    }
    .map_err(|_| last_winhttp_error("read HTTP status"))?;

    let mut cl_buf = [0u16; 32];
    let mut cl_bytes = (cl_buf.len() * 2) as u32;
    let content_length = unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_CONTENT_LENGTH,
            PCWSTR::null(),
            Some(cl_buf.as_mut_ptr().cast::<c_void>()),
            &mut cl_bytes,
            std::ptr::null_mut(),
        )
    }
    .ok()
    .and_then(|()| {
        let len = (cl_bytes as usize / 2).min(cl_buf.len());
        String::from_utf16(&cl_buf[..len]).ok()?.trim().parse::<u64>().ok()
    });

    Ok(WinHttpResponse {
        _session: session,
        _connect: connect,
        request,
        status,
        content_length,
    })
}

fn read_body(
    response: &WinHttpResponse,
    max_bytes: u64,
    mut on_chunk: impl FnMut(&[u8]),
) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let mut read = 0u32;
        // SAFETY: valid response handle and writable chunk buffer.
        unsafe {
            WinHttpReadData(
                response.request.0,
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as u32,
                &mut read,
            )
        }
        .map_err(|_| last_winhttp_error("read update response body"))?;
        if read == 0 {
            break;
        }
        let n = read as usize;
        if bytes.len() as u64 + n as u64 > max_bytes {
            return Err(format!("response is larger than {} MB", max_bytes / (1024 * 1024)));
        }
        bytes.extend_from_slice(&chunk[..n]);
        on_chunk(&chunk[..n]);
    }
    Ok(bytes)
}

/// `check()`: `Some` when the published release is newer than this build.
pub fn check(timeout: Duration, no_cache: bool, current_version: &str) -> Result<Option<Update>, String> {
    if crate::lib::fixture::get().is_some() {
        return Ok(None); // parity runs: the mocked original answers "no update" too
    }
    let response = winhttp_get(ENDPOINT, timeout, "application/json", no_cache)?;
    if response.status == 204 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status) {
        return Err(format!("HTTP status {}", response.status));
    }
    let body = read_body(&response, MAX_MANIFEST_BYTES, |_| {})?;
    let release: Release = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    let remote = semver::Version::parse(release.version.trim_start_matches('v')).map_err(|error| error.to_string())?;
    let current = semver::Version::parse(current_version.trim_start_matches('v')).map_err(|error| error.to_string())?;
    let (url, signature) = match release.platforms {
        Some(mut platforms) => {
            let platform = platforms
                .remove(TARGET)
                .or_else(|| platforms.remove("windows-x86_64"))
                .ok_or_else(|| format!("the platform `{TARGET}` was not found in the response `platforms` object"))?;
            (platform.url, platform.signature)
        }
        None => (
            release.url.ok_or("the `url` field was not set on the updater response")?,
            release.signature.ok_or("the `signature` field was not set on the updater response")?,
        ),
    };
    Ok((remote > current).then(|| Update { version: remote.to_string(), url, signature }))
}

pub enum DownloadEvent {
    Started { content_length: Option<u64> },
    Progress { chunk_length: u64 },
}

/// Downloads and verifies the installer; `on_event` reports progress.
pub fn download(update: &Update, timeout: Duration, mut on_event: impl FnMut(DownloadEvent)) -> Result<Vec<u8>, String> {
    let response = winhttp_get(&update.url, timeout, "application/octet-stream", false)?;
    if !(200..300).contains(&response.status) {
        return Err(format!("HTTP status {}", response.status));
    }
    on_event(DownloadEvent::Started { content_length: response.content_length });
    let bytes = read_body(&response, MAX_INSTALLER_BYTES, |chunk| {
        on_event(DownloadEvent::Progress { chunk_length: chunk.len() as u64 });
    })?;
    verify_signature(&bytes, &update.signature)?;
    Ok(bytes)
}

fn base64_text(value: &str) -> Result<String, String> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(value).map_err(|error| error.to_string())?;
    String::from_utf8(bytes).map_err(|_| "signature is not UTF-8".to_string())
}

fn verify_signature(data: &[u8], signature: &str) -> Result<(), String> {
    let public_key =
        minisign_verify::PublicKey::decode(&base64_text(PUBKEY)?).map_err(|error| error.to_string())?;
    let signature =
        minisign_verify::Signature::decode(&base64_text(signature)?).map_err(|error| error.to_string())?;
    public_key.verify(data, &signature, true).map_err(|error| error.to_string())
}

/// Writes the NSIS installer and starts it in passive mode with restart
/// (`/P /R /UPDATE /ARGS`), then exits, as the Tauri updater does.
pub fn install(update: &Update, bytes: &[u8]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOW;
    use windows::core::{PCWSTR, w};

    if bytes.len() < 2 || &bytes[..2] != b"MZ" {
        return Err("invalid updater binary format".into());
    }
    let dir = std::env::temp_dir().join(format!("Prism-{}-updater", update.version));
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join(format!("Prism_{}_x64-setup.exe", update.version));
    std::fs::write(&path, bytes).map_err(|error| error.to_string())?;
    let file: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let parameters: Vec<u16> = "/P /R /UPDATE /ARGS".encode_utf16().chain(Some(0)).collect();
    let started = unsafe {
        ShellExecuteW(None, w!("open"), PCWSTR(file.as_ptr()), PCWSTR(parameters.as_ptr()), None, SW_SHOW)
    };
    // ShellExecuteW reports failure as a value of 32 or less: Prism keeps
    // running and the update shows the error instead of exiting.
    if started.0 as isize <= 32 {
        return Err(format!("could not start the installer (error {})", started.0 as isize));
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crack_url_handles_https_and_custom_ports() {
        let gh = crack_url(ENDPOINT).expect("crack github endpoint");
        assert!(gh.https);
        assert_eq!(gh.port, 443);
        assert_eq!(String::from_utf16_lossy(&gh.host[..gh.host.len() - 1]), "github.com");
        assert!(String::from_utf16_lossy(&gh.path_and_query[..gh.path_and_query.len() - 1]).ends_with("latest.json"));

        let local = crack_url("http://127.0.0.1:8080/update?v=1").expect("crack local url");
        assert!(!local.https);
        assert_eq!(local.port, 8080);
        assert_eq!(String::from_utf16_lossy(&local.host[..local.host.len() - 1]), "127.0.0.1");
        assert_eq!(
            String::from_utf16_lossy(&local.path_and_query[..local.path_and_query.len() - 1]),
            "/update?v=1"
        );

        assert!(crack_url("ftp://example.com/file").is_err());
    }
}
