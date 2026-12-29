//! Security-hardened GitHub Releases OTA updater for Downshift.
//!
//! Guarantees:
//! - Strict HTTPS host allowlist validated on the initial URL AND every redirect hop (max 5).
//! - Hard byte caps on `SHA256SUMS.txt` (256 KiB) and release binary (64 MiB).
//! - Mandatory SHA-256 verification and PE `MZ` magic check before staging or swapping.
//! - Preflights write permission in the executable's directory before touching the GPU or disk.
//! - Re-verifies staged SHA-256 immediately before swapping, calls `restore_gpu()` first,
//!   renames running `.exe` -> `.exe.old` via `MoveFileExW`, installs new binary, verifies its
//!   destination SHA-256, and rolls back `.exe.old` -> `.exe` on ANY post-rename error.
//! - Never auto-installs without an explicit user click.

use ps_core::storage::ensure_no_reparse_point;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::core::PCWSTR;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_REFRESH, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_LOCATION, WINHTTP_QUERY_STATUS_CODE,
};
use windows::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD_SHA: &str = env!("PS_BUILD_SHA");
pub const GITHUB_REPO: &str = env!("PS_GITHUB_REPO");
pub const GITHUB_REPO_URL: &str = "https://github.com/zacariec/downshift";
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/zacariec/downshift/releases/latest";

pub const MAX_SUMS_BYTES: usize = 256 * 1024;
pub const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

const ALLOWED_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

const PREFERRED_ASSET_NAME: &str = "Downshift-win64.exe";
const FALLBACK_ASSET_NAME: &str = "Downshift.exe";
const SUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateError {
    InvalidUrl(String),
    Network(String),
    HttpStatus(u16, String),
    TooLarge(String),
    InvalidResponse(String),
    Integrity(String),
    NeedsElevation(String),
    Io(String),
    RollbackFailed { cause: String, rollback: String },
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(m)
            | Self::Network(m)
            | Self::TooLarge(m)
            | Self::InvalidResponse(m)
            | Self::Integrity(m)
            | Self::NeedsElevation(m)
            | Self::Io(m) => f.write_str(m),
            Self::HttpStatus(code, m) => write!(f, "HTTP {code}: {m}"),
            Self::RollbackFailed { cause, rollback } => {
                write!(f, "Update failed ({cause}); rollback also failed ({rollback}).")
            }
        }
    }
}

impl std::error::Error for UpdateError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait UpdateTransport: Send + Sync {
    fn get_bytes(
        &self,
        url: &str,
        accept: &str,
        max_bytes: usize,
        on_progress: &dyn Fn(u8),
    ) -> Result<HttpResponse, UpdateError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub release_url: String,
    pub release_notes: String,
    pub asset_name: String,
    pub asset_url: String,
    pub sums_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate,
    NoReleasesYet,
    Available(ReleaseInfo),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
    pub asset_name: String,
    pub path: PathBuf,
    pub expected_sha256: String,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}

pub fn is_allowed_external_url(url: &str) -> bool {
    if url
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return false;
    }
    url == GITHUB_REPO_URL
        || url
            .strip_prefix(GITHUB_REPO_URL)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn validate_allowed_https_url(url: &str) -> Result<ParsedUrl, UpdateError> {
    if url.is_empty() || url.len() > 4096 {
        return Err(UpdateError::InvalidUrl("URL is empty or too long.".into()));
    }
    if url
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err(UpdateError::InvalidUrl(
            "URL contains invalid control or whitespace characters.".into(),
        ));
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(UpdateError::InvalidUrl(
            "Only HTTPS URLs are permitted for updates.".into(),
        ));
    };

    // Split authority from path/query/fragment.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];
    // Strip fragment if present.
    let path_and_query = match tail.find('#') {
        Some(idx) => &tail[..idx],
        None => tail,
    };
    let path_and_query = if path_and_query.is_empty() {
        "/".to_string()
    } else if path_and_query.starts_with('?') {
        format!("/{path_and_query}")
    } else {
        path_and_query.to_string()
    };

    if authority.is_empty() {
        return Err(UpdateError::InvalidUrl("URL is missing host.".into()));
    }
    if authority.contains('@') {
        return Err(UpdateError::InvalidUrl(
            "Userinfo in update URLs is not allowed.".into(),
        ));
    }

    let (host_raw, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| UpdateError::InvalidUrl("Invalid port in update URL.".into()))?;
        if port != 443 {
            return Err(UpdateError::InvalidUrl(
                "Only standard HTTPS port 443 is permitted.".into(),
            ));
        }
        (h, port)
    } else {
        (authority, 443u16)
    };

    let host = host_raw.to_ascii_lowercase();
    if !ALLOWED_HOSTS.contains(&host.as_str()) {
        return Err(UpdateError::InvalidUrl(format!(
            "Disallowed update host: {host}"
        )));
    }

    Ok(ParsedUrl {
        host,
        port,
        path_and_query,
    })
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct WinHttpHandle(*mut core::ffi::c_void);

impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

pub struct WinHttpTransport;

impl WinHttpTransport {
    fn query_status_code(hreq: *mut core::ffi::c_void) -> Result<u16, UpdateError> {
        let mut status: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        let mut idx = 0u32;
        unsafe {
            WinHttpQueryHeaders(
                hreq,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut status as *mut u32 as *mut core::ffi::c_void),
                &mut len,
                &mut idx,
            )
            .map_err(|e| UpdateError::Network(format!("Failed to read HTTP status: {e}")))?;
        }
        Ok(status as u16)
    }

    fn query_content_length(hreq: *mut core::ffi::c_void) -> Option<u64> {
        let mut cl: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        let mut idx = 0u32;
        let ok = unsafe {
            WinHttpQueryHeaders(
                hreq,
                WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(&mut cl as *mut u32 as *mut core::ffi::c_void),
                &mut len,
                &mut idx,
            )
        };
        if ok.is_ok() && cl > 0 {
            Some(cl as u64)
        } else {
            None
        }
    }

    fn query_location(hreq: *mut core::ffi::c_void) -> Result<String, UpdateError> {
        let mut needed: u32 = 0;
        let mut idx = 0u32;
        unsafe {
            let _ = WinHttpQueryHeaders(
                hreq,
                WINHTTP_QUERY_LOCATION,
                PCWSTR::null(),
                None,
                &mut needed,
                &mut idx,
            );
        }
        if needed == 0 || needed > 8192 {
            return Err(UpdateError::Network(
                "Redirect response missing valid Location header.".into(),
            ));
        }
        let mut buf = vec![0u16; (needed as usize / 2) + 2];
        let mut len = needed;
        idx = 0;
        unsafe {
            WinHttpQueryHeaders(
                hreq,
                WINHTTP_QUERY_LOCATION,
                PCWSTR::null(),
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut len,
                &mut idx,
            )
            .map_err(|e| UpdateError::Network(format!("Failed to read redirect Location: {e}")))?;
        }
        let units = (len as usize / 2).min(buf.len());
        let s = String::from_utf16_lossy(&buf[..units]);
        Ok(s.trim_end_matches('\0').trim().to_string())
    }
}

impl UpdateTransport for WinHttpTransport {
    fn get_bytes(
        &self,
        url: &str,
        accept: &str,
        max_bytes: usize,
        on_progress: &dyn Fn(u8),
    ) -> Result<HttpResponse, UpdateError> {
        let ua = format!("Downshift/{APP_VERSION}");
        let ua_w = to_wide(&ua);
        let session = unsafe {
            WinHttpOpen(
                PCWSTR(ua_w.as_ptr()),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
        if session.is_null() {
            return Err(UpdateError::Network(format!(
                "WinHttpOpen failed ({}).",
                io::Error::last_os_error()
            )));
        }
        let session = WinHttpHandle(session);

        // Disable automatic redirects so every Location header is checked against ALLOWED_HOSTS.
        let never_redirect: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        unsafe {
            WinHttpSetOption(
                Some(session.0),
                WINHTTP_OPTION_REDIRECT_POLICY,
                Some(std::slice::from_raw_parts(
                    &never_redirect as *const u32 as *const u8,
                    std::mem::size_of::<u32>(),
                )),
            )
            .map_err(|e| {
                UpdateError::Network(format!("Failed to configure redirect policy: {e}"))
            })?;
            let _ = WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
        }

        let mut current_url = url.to_string();
        let headers_str = format!("Accept: {accept}\r\n");
        let headers_w = to_wide(&headers_str);
        // Exclude trailing null terminator when passing character count.
        let headers_slice = &headers_w[..headers_w.len().saturating_sub(1)];

        for hop in 0..=MAX_REDIRECTS {
            let parsed = validate_allowed_https_url(&current_url)?;
            let host_w = to_wide(&parsed.host);
            let verb_w = to_wide("GET");
            let path_w = to_wide(&parsed.path_and_query);

            let conn = unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), parsed.port, 0) };
            if conn.is_null() {
                return Err(UpdateError::Network(format!(
                    "Failed to connect to {}: {}",
                    parsed.host,
                    io::Error::last_os_error()
                )));
            }
            let conn = WinHttpHandle(conn);

            let req = unsafe {
                WinHttpOpenRequest(
                    conn.0,
                    PCWSTR(verb_w.as_ptr()),
                    PCWSTR(path_w.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE | WINHTTP_FLAG_REFRESH,
                )
            };
            if req.is_null() {
                return Err(UpdateError::Network(format!(
                    "WinHttpOpenRequest failed: {}",
                    io::Error::last_os_error()
                )));
            }
            let req = WinHttpHandle(req);

            unsafe {
                WinHttpSendRequest(req.0, Some(headers_slice), None, 0, 0, 0)
                    .map_err(|e| UpdateError::Network(format!("Request failed: {e}")))?;
                WinHttpReceiveResponse(req.0, std::ptr::null_mut())
                    .map_err(|e| UpdateError::Network(format!("Response failed: {e}")))?;
            }

            let status = Self::query_status_code(req.0)?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if hop >= MAX_REDIRECTS {
                    return Err(UpdateError::Network("Too many HTTP redirects.".into()));
                }
                let next_url = Self::query_location(req.0)?;
                // Validate redirect target immediately before next loop iteration.
                validate_allowed_https_url(&next_url)?;
                current_url = next_url;
                continue;
            }

            if let Some(cl) = Self::query_content_length(req.0) {
                if cl > max_bytes as u64 {
                    return Err(UpdateError::TooLarge(format!(
                        "Response exceeds limit ({cl} bytes > {max_bytes} bytes)."
                    )));
                }
            }

            let content_len = Self::query_content_length(req.0);
            let mut body = Vec::new();
            let mut last_pct: u8 = 0;

            loop {
                let mut avail: u32 = 0;
                unsafe {
                    WinHttpQueryDataAvailable(req.0, &mut avail)
                        .map_err(|e| UpdateError::Network(format!("Read error: {e}")))?;
                }
                if avail == 0 {
                    break;
                }
                let remaining = max_bytes.saturating_sub(body.len());
                if remaining == 0 {
                    return Err(UpdateError::TooLarge(format!(
                        "Download exceeded {max_bytes} byte safety limit."
                    )));
                }
                let to_read = (avail as usize).min(64 * 1024).min(remaining + 1);
                let mut chunk = vec![0u8; to_read];
                let mut read: u32 = 0;
                unsafe {
                    WinHttpReadData(
                        req.0,
                        chunk.as_mut_ptr() as *mut core::ffi::c_void,
                        to_read as u32,
                        &mut read,
                    )
                    .map_err(|e| UpdateError::Network(format!("Read error: {e}")))?;
                }
                if read == 0 {
                    break;
                }
                if body.len() + read as usize > max_bytes {
                    return Err(UpdateError::TooLarge(format!(
                        "Download exceeded {max_bytes} byte safety limit."
                    )));
                }
                body.extend_from_slice(&chunk[..read as usize]);
                if let Some(total) = content_len {
                    if total > 0 {
                        let pct = ((body.len() as u64 * 100) / total).min(100) as u8;
                        if pct != last_pct {
                            last_pct = pct;
                            on_progress(pct);
                        }
                    }
                }
            }

            return Ok(HttpResponse { status, body });
        }

        Err(UpdateError::Network("Too many HTTP redirects.".into()))
    }
}

pub fn check_latest_release(
    current_version: &str,
    transport: &dyn UpdateTransport,
) -> Result<UpdateCheckResult, UpdateError> {
    let cur_str = current_version.trim().trim_start_matches(['v', 'V']);
    let current_ver = Version::parse(cur_str).map_err(|e| {
        UpdateError::InvalidResponse(format!("Invalid current version '{current_version}': {e}"))
    })?;

    let resp = transport.get_bytes(
        RELEASES_API_URL,
        "application/vnd.github+json",
        MAX_SUMS_BYTES,
        &|_| {},
    )?;

    if resp.status == 404 {
        return Ok(UpdateCheckResult::NoReleasesYet);
    }
    if resp.status != 200 {
        return Err(UpdateError::HttpStatus(
            resp.status,
            "Could not check GitHub Releases.".into(),
        ));
    }

    let release: GithubRelease = serde_json::from_slice(&resp.body)
        .map_err(|e| UpdateError::InvalidResponse(format!("Invalid release metadata: {e}")))?;

    if release.draft || release.prerelease {
        return Ok(UpdateCheckResult::UpToDate);
    }

    let remote_str = release.tag_name.trim().trim_start_matches(['v', 'V']);
    let remote_ver = Version::parse(remote_str).map_err(|e| {
        UpdateError::InvalidResponse(format!("Invalid release tag '{}': {e}", release.tag_name))
    })?;

    if remote_ver <= current_ver {
        return Ok(UpdateCheckResult::UpToDate);
    }

    let exe_asset = release
        .assets
        .iter()
        .find(|a| a.name == PREFERRED_ASSET_NAME)
        .or_else(|| release.assets.iter().find(|a| a.name == FALLBACK_ASSET_NAME))
        .ok_or_else(|| {
            UpdateError::InvalidResponse(format!(
                "Release {} is missing a Windows binary asset.",
                release.tag_name
            ))
        })?;

    let sums_asset = release
        .assets
        .iter()
        .find(|a| a.name == SUMS_ASSET_NAME)
        .ok_or_else(|| {
            UpdateError::InvalidResponse(format!(
                "Release {} is missing {SUMS_ASSET_NAME}.",
                release.tag_name
            ))
        })?;

    validate_allowed_https_url(&exe_asset.browser_download_url)?;
    validate_allowed_https_url(&sums_asset.browser_download_url)?;

    let release_url = if is_allowed_external_url(&release.html_url) {
        release.html_url
    } else {
        format!("{GITHUB_REPO_URL}/releases/tag/{}", release.tag_name)
    };

    Ok(UpdateCheckResult::Available(ReleaseInfo {
        version: remote_ver.to_string(),
        tag_name: release.tag_name,
        release_url,
        release_notes: release.body.unwrap_or_default(),
        asset_name: exe_asset.name.clone(),
        asset_url: exe_asset.browser_download_url.clone(),
        sums_url: sums_asset.browser_download_url.clone(),
    }))
}

pub fn parse_sha256_sums(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Standard formats: "<64-hex>  <name>" or "<64-hex> *<name>" (also tolerate single space).
        let Some((hash_part, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let hash = hash_part.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name = rest.trim_start().trim_start_matches('*').trim();
        if name == asset_name {
            return Some(hash);
        }
    }
    None
}

pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_hex_file(path: &Path) -> Result<String, UpdateError> {
    let mut file = fs::File::open(path)
        .map_err(|e| UpdateError::Io(format!("Failed to open {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| UpdateError::Io(format!("Failed to read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn verify_pe_bytes(bytes: &[u8]) -> Result<(), UpdateError> {
    if bytes.len() <= 64 || !bytes.starts_with(b"MZ") {
        return Err(UpdateError::Integrity(
            "Downloaded file is not a valid Windows executable.".into(),
        ));
    }
    Ok(())
}

pub fn download_and_verify(
    release: &ReleaseInfo,
    staging_root: &Path,
    transport: &dyn UpdateTransport,
    on_progress: impl Fn(u8),
) -> Result<StagedUpdate, UpdateError> {
    validate_allowed_https_url(&release.sums_url)?;
    validate_allowed_https_url(&release.asset_url)?;

    if staging_root.exists() {
        ensure_no_reparse_point(staging_root)
            .map_err(|e| UpdateError::Io(format!("Unsafe staging directory: {e}")))?;
    }
    fs::create_dir_all(staging_root)
        .map_err(|e| UpdateError::Io(format!("Cannot create staging directory: {e}")))?;
    ensure_no_reparse_point(staging_root)
        .map_err(|e| UpdateError::Io(format!("Unsafe staging directory: {e}")))?;

    // Validate version/asset names cannot escape staging_root.
    if release.version.contains(['/', '\\']) || release.version.contains("..") {
        return Err(UpdateError::InvalidResponse(
            "Invalid release version path segment.".into(),
        ));
    }
    if release.asset_name.contains(['/', '\\']) || release.asset_name.contains("..") {
        return Err(UpdateError::InvalidResponse(
            "Invalid release asset filename.".into(),
        ));
    }

    let sums_resp = transport.get_bytes(
        &release.sums_url,
        "text/plain, application/octet-stream",
        MAX_SUMS_BYTES,
        &|_| {},
    )?;
    if sums_resp.status != 200 {
        return Err(UpdateError::HttpStatus(
            sums_resp.status,
            format!("Failed to download {SUMS_ASSET_NAME}."),
        ));
    }
    let sums_text = std::str::from_utf8(&sums_resp.body)
        .map_err(|_| UpdateError::Integrity(format!("{SUMS_ASSET_NAME} is not valid UTF-8.")))?;
    let expected_sha = parse_sha256_sums(sums_text, &release.asset_name).ok_or_else(|| {
        UpdateError::Integrity(format!(
            "{SUMS_ASSET_NAME} does not contain a SHA-256 checksum for {}.",
            release.asset_name
        ))
    })?;

    let ver_dir = staging_root.join(&release.version);
    if ver_dir.exists() {
        ensure_no_reparse_point(&ver_dir)
            .map_err(|e| UpdateError::Io(format!("Unsafe version staging dir: {e}")))?;
    }
    fs::create_dir_all(&ver_dir)
        .map_err(|e| UpdateError::Io(format!("Cannot create version staging dir: {e}")))?;
    ensure_no_reparse_point(&ver_dir)
        .map_err(|e| UpdateError::Io(format!("Unsafe version staging dir: {e}")))?;

    let tmp_path = ver_dir.join(format!("{}.part", release.asset_name));
    let final_path = ver_dir.join(&release.asset_name);
    let _ = fs::remove_file(&tmp_path);

    let bin_resp = transport.get_bytes(
        &release.asset_url,
        "application/octet-stream",
        MAX_ASSET_BYTES,
        &on_progress,
    )?;
    if bin_resp.status != 200 {
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::HttpStatus(
            bin_resp.status,
            format!("Failed to download {}.", release.asset_name),
        ));
    }

    // Write temp file first so verification failure cleans it up cleanly.
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)
            .map_err(|e| UpdateError::Io(format!("Cannot write temp update file: {e}")))?;
        f.write_all(&bin_resp.body)
            .and_then(|_| f.sync_all())
            .map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                UpdateError::Io(format!("Failed writing temp update file: {e}"))
            })?;
    }

    if let Err(e) = verify_pe_bytes(&bin_resp.body) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let actual_sha = sha256_hex_bytes(&bin_resp.body);
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&tmp_path);
        return Err(UpdateError::Integrity(format!(
            "SHA-256 mismatch (expected {}, got {}).",
            &expected_sha[..12],
            &actual_sha[..12]
        )));
    }

    move_file_replace(&tmp_path, &final_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        UpdateError::Io(format!("Failed to finalize staged update: {e}"))
    })?;

    Ok(StagedUpdate {
        version: release.version.clone(),
        asset_name: release.asset_name.clone(),
        path: final_path,
        expected_sha256: expected_sha,
    })
}

fn move_file_replace(src: &Path, dst: &Path) -> io::Result<()> {
    let src_w = to_wide(&src.to_string_lossy());
    let dst_w = to_wide(&dst.to_string_lossy());
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))
    }
}

fn preflight_dir_writable(dir: &Path) -> Result<(), UpdateError> {
    let probe = dir.join(format!(".ps-update-probe-{}", std::process::id()));
    match OpenOptions::new().create_new(true).write(true).open(&probe) {
        Ok(mut f) => {
            let _ = f.write_all(b"ok");
            drop(f);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(UpdateError::NeedsElevation(
            "Restart as administrator to install this update.".into(),
        )),
        Err(e) => Err(UpdateError::Io(format!(
            "Install folder is not writable ({e})."
        ))),
    }
}

fn old_binary_path(current_exe: &Path) -> PathBuf {
    let mut os = current_exe.as_os_str().to_os_string();
    os.push(".old");
    PathBuf::from(os)
}

pub fn apply_staged_update_with_hooks(
    staged: &StagedUpdate,
    current_exe: &Path,
    was_elevated: bool,
    restore_gpu: impl FnOnce(),
    install_copy: impl FnOnce(&Path, &Path) -> io::Result<()>,
    spawner: impl FnOnce(&Path, &[&str]) -> io::Result<()>,
) -> Result<(), UpdateError> {
    let parent = current_exe.parent().ok_or_else(|| {
        UpdateError::Io("Cannot determine executable directory for update.".into())
    })?;

    preflight_dir_writable(parent)?;

    // Re-verify staged binary SHA-256 right before restoring GPU or swapping anything.
    let staged_sha = sha256_hex_file(&staged.path)?;
    if staged_sha != staged.expected_sha256 {
        return Err(UpdateError::Integrity(
            "Staged update failed final SHA-256 verification.".into(),
        ));
    }

    // Safely restore GPU stock baseline before replacing the binary.
    restore_gpu();

    let backup_path = old_binary_path(current_exe);
    move_file_replace(current_exe, &backup_path)
        .map_err(|e| UpdateError::Io(format!("Failed to back up current binary: {e}")))?;

    let swap_result: Result<(), String> = (|| {
        install_copy(&staged.path, current_exe)
            .map_err(|e| format!("Failed to install updated binary: {e}"))?;
        let installed_sha = sha256_hex_file(current_exe).map_err(|e| e.to_string())?;
        if installed_sha != staged.expected_sha256 {
            return Err("Installed binary failed post-copy SHA-256 verification.".into());
        }
        Ok(())
    })();

    if let Err(cause) = swap_result {
        let _ = fs::remove_file(current_exe);
        if let Err(rb_err) = move_file_replace(&backup_path, current_exe) {
            return Err(UpdateError::RollbackFailed {
                cause,
                rollback: rb_err.to_string(),
            });
        }
        return Err(UpdateError::Io(cause));
    }

    let args: Vec<&str> = if was_elevated {
        vec!["--after-update", "--elevated"]
    } else {
        vec!["--after-update"]
    };
    if let Err(e) = spawner(current_exe, &args) {
        // Keep the verified new binary in place and report the spawn failure honestly.
        return Err(UpdateError::Io(format!(
            "Update installed, but automatic restart failed: {e}"
        )));
    }

    Ok(())
}

pub fn apply_staged_update(
    staged: &StagedUpdate,
    current_exe: &Path,
    was_elevated: bool,
    restore_gpu: impl FnOnce(),
) -> Result<(), UpdateError> {
    apply_staged_update_with_hooks(
        staged,
        current_exe,
        was_elevated,
        restore_gpu,
        |src, dst| {
            let mut reader = fs::File::open(src)?;
            let mut writer = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(dst)?;
            io::copy(&mut reader, &mut writer)?;
            writer.sync_all()?;
            Ok(())
        },
        |exe, args| {
            Command::new(exe).args(args).spawn().map(|_| ())
        },
    )
}

pub fn cleanup_old_binary(current_exe: &Path, updates_dir: Option<&Path>) {
    let old = old_binary_path(current_exe);
    if old.exists() {
        let _ = fs::remove_file(&old);
    }
    if let Some(dir) = updates_dir {
        if dir.is_dir() && ensure_no_reparse_point(dir).is_ok() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;

    struct MockTransport {
        responses: HashMap<String, HttpResponse>,
    }

    impl UpdateTransport for MockTransport {
        fn get_bytes(
            &self,
            url: &str,
            _accept: &str,
            max_bytes: usize,
            on_progress: &dyn Fn(u8),
        ) -> Result<HttpResponse, UpdateError> {
            let resp = self
                .responses
                .get(url)
                .cloned()
                .ok_or_else(|| UpdateError::Network(format!("Unmocked URL: {url}")))?;
            if resp.body.len() > max_bytes {
                return Err(UpdateError::TooLarge("too large".into()));
            }
            on_progress(50);
            on_progress(100);
            Ok(resp)
        }
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "Downshift.Updater.{tag}.{}",
                Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn release_json(tag: &str, draft: bool, prerelease: bool) -> Vec<u8> {
        format!(
            r#"{{
                "tag_name": "{tag}",
                "draft": {draft},
                "prerelease": {prerelease},
                "html_url": "https://github.com/zacariec/downshift/releases/tag/{tag}",
                "body": "Bug fixes",
                "assets": [
                    {{
                        "name": "Downshift-win64.exe",
                        "browser_download_url": "https://github.com/zacariec/downshift/releases/download/{tag}/Downshift-win64.exe"
                    }},
                    {{
                        "name": "SHA256SUMS.txt",
                        "browser_download_url": "https://github.com/zacariec/downshift/releases/download/{tag}/SHA256SUMS.txt"
                    }}
                ]
            }}"#
        )
        .into_bytes()
    }

    #[test]
    fn url_allowlist_accepts_github_https_and_rejects_untrusted() {
        assert!(validate_allowed_https_url(RELEASES_API_URL).is_ok());
        assert!(validate_allowed_https_url(
            "https://github.com/zacariec/downshift/releases/download/v3.2.2/Downshift.exe"
        )
        .is_ok());
        assert!(validate_allowed_https_url("https://objects.githubusercontent.com/abc").is_ok());
        assert!(validate_allowed_https_url("https://release-assets.githubusercontent.com/abc").is_ok());
        assert!(validate_allowed_https_url("https://github-releases.githubusercontent.com/abc").is_ok());

        // Reject HTTP, userinfo, non-443 port, unknown hosts, control chars.
        assert!(validate_allowed_https_url("http://api.github.com/repos/x/y").is_err());
        assert!(validate_allowed_https_url("https://evil.example.com/file.exe").is_err());
        assert!(validate_allowed_https_url("https://user:pass@github.com/x").is_err());
        assert!(validate_allowed_https_url("https://github.com:8443/x").is_err());
        assert!(validate_allowed_https_url("https://github.com/a\nb").is_err());

        assert!(is_allowed_external_url(GITHUB_REPO_URL));
        assert!(is_allowed_external_url(
            "https://github.com/zacariec/downshift/releases/tag/v3.2.1"
        ));
        assert!(!is_allowed_external_url(
            "https://github.com/zacariec/downshift.evil.example/x"
        ));
        assert!(!is_allowed_external_url("https://evil.example.com/"));
    }

    #[test]
    fn check_latest_release_semver_draft_prerelease_and_404() {
        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 404,
                body: vec![],
            },
        );
        assert_eq!(
            check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap(),
            UpdateCheckResult::NoReleasesYet
        );

        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 200,
                body: release_json("v3.2.2", true, false),
            },
        );
        assert_eq!(
            check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap(),
            UpdateCheckResult::UpToDate
        );

        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 200,
                body: release_json("v3.3.0-beta.1", false, true),
            },
        );
        assert_eq!(
            check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap(),
            UpdateCheckResult::UpToDate
        );

        // Equal version -> UpToDate; older version (downgrade) -> UpToDate.
        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 200,
                body: release_json("v3.2.1", false, false),
            },
        );
        assert_eq!(
            check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap(),
            UpdateCheckResult::UpToDate
        );
        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 200,
                body: release_json("v3.2.0", false, false),
            },
        );
        assert_eq!(
            check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap(),
            UpdateCheckResult::UpToDate
        );

        // Newer stable release -> Available.
        let mut map = HashMap::new();
        map.insert(
            RELEASES_API_URL.into(),
            HttpResponse {
                status: 200,
                body: release_json("v3.2.2", false, false),
            },
        );
        match check_latest_release("3.2.1", &MockTransport { responses: map }).unwrap() {
            UpdateCheckResult::Available(info) => {
                assert_eq!(info.version, "3.2.2");
                assert_eq!(info.asset_name, "Downshift-win64.exe");
            }
            other => panic!("Expected Available, got {other:?}"),
        }
    }

    #[test]
    fn sha256sums_and_download_verify_reject_corruption_missing_and_non_pe() {
        let dir = TempDir::new("verify");
        let mut good_pe = vec![0u8; 256];
        good_pe[0] = b'M';
        good_pe[1] = b'Z';
        let good_sha = sha256_hex_bytes(&good_pe);

        let sums = format!(
            "{good_sha}  Downshift-win64.exe\n\
             {} *other.exe\n",
            "a".repeat(64)
        );
        assert_eq!(
            parse_sha256_sums(&sums, "Downshift-win64.exe").as_deref(),
            Some(good_sha.as_str())
        );
        assert_eq!(
            parse_sha256_sums(&sums, "other.exe").as_deref(),
            Some("a".repeat(64).as_str())
        );
        assert!(parse_sha256_sums(&sums, "missing.exe").is_none());

        let release = ReleaseInfo {
            version: "3.2.2".into(),
            tag_name: "v3.2.2".into(),
            release_url: format!("{GITHUB_REPO_URL}/releases/tag/v3.2.2"),
            release_notes: "Fixes".into(),
            asset_name: "Downshift-win64.exe".into(),
            asset_url: "https://github.com/zacariec/downshift/releases/download/v3.2.2/Downshift-win64.exe".into(),
            sums_url: "https://github.com/zacariec/downshift/releases/download/v3.2.2/SHA256SUMS.txt".into(),
        };

        // 1. Happy path
        let mut map = HashMap::new();
        map.insert(
            release.sums_url.clone(),
            HttpResponse {
                status: 200,
                body: sums.as_bytes().to_vec(),
            },
        );
        map.insert(
            release.asset_url.clone(),
            HttpResponse {
                status: 200,
                body: good_pe.clone(),
            },
        );
        let pcts = Arc::new(Mutex::new(Vec::new()));
        let pcts_cb = Arc::clone(&pcts);
        let staged = download_and_verify(&release, &dir.0, &MockTransport { responses: map }, |p| {
            pcts_cb.lock().unwrap().push(p);
        })
        .unwrap();
        assert!(staged.path.exists());
        assert_eq!(staged.expected_sha256, good_sha);
        assert!(!pcts.lock().unwrap().is_empty());

        // 2. 1-bit corruption fails and deletes partial file
        let mut bad_pe = good_pe.clone();
        bad_pe[100] ^= 0x01;
        let mut map = HashMap::new();
        map.insert(
            release.sums_url.clone(),
            HttpResponse {
                status: 200,
                body: sums.as_bytes().to_vec(),
            },
        );
        map.insert(
            release.asset_url.clone(),
            HttpResponse {
                status: 200,
                body: bad_pe,
            },
        );
        let dir_corrupt = TempDir::new("corrupt");
        assert!(matches!(
            download_and_verify(&release, &dir_corrupt.0, &MockTransport { responses: map }, |_| {}),
            Err(UpdateError::Integrity(_))
        ));
        assert!(!dir_corrupt
            .0
            .join("3.2.2")
            .join("Downshift-win64.exe.part")
            .exists());

        // 3. Missing hash entry fails
        let mut map = HashMap::new();
        map.insert(
            release.sums_url.clone(),
            HttpResponse {
                status: 200,
                body: format!("{}  unrelated.exe\n", "b".repeat(64)).into_bytes(),
            },
        );
        assert!(matches!(
            download_and_verify(&release, &dir_corrupt.0, &MockTransport { responses: map }, |_| {}),
            Err(UpdateError::Integrity(_))
        ));

        // 4. Non-MZ payload fails even with matching hash
        let non_pe = vec![0x42u8; 256];
        let non_pe_sha = sha256_hex_bytes(&non_pe);
        let mut map = HashMap::new();
        map.insert(
            release.sums_url.clone(),
            HttpResponse {
                status: 200,
                body: format!("{non_pe_sha}  Downshift-win64.exe\n").into_bytes(),
            },
        );
        map.insert(
            release.asset_url.clone(),
            HttpResponse {
                status: 200,
                body: non_pe,
            },
        );
        assert!(matches!(
            download_and_verify(&release, &dir_corrupt.0, &MockTransport { responses: map }, |_| {}),
            Err(UpdateError::Integrity(_))
        ));
    }

    #[test]
    fn apply_staged_update_swaps_restores_spawns_and_rolls_back_on_error() {
        let dir = TempDir::new("swap");
        let cur_exe = dir.0.join("Downshift.exe");
        let staged_path = dir.0.join("staged.exe");
        let old_bytes = b"MZ-old-binary-content-0000000000000000000000000000000000000000000000";
        let new_bytes = b"MZ-new-binary-content-1111111111111111111111111111111111111111111111";
        fs::write(&cur_exe, old_bytes).unwrap();
        fs::write(&staged_path, new_bytes).unwrap();
        let staged = StagedUpdate {
            version: "3.2.2".into(),
            asset_name: "Downshift-win64.exe".into(),
            path: staged_path.clone(),
            expected_sha256: sha256_hex_bytes(new_bytes),
        };

        // 1. Injected copy error rolls back .old -> current_exe cleanly!
        let restored = Arc::new(AtomicBool::new(false));
        let restored_cb = Arc::clone(&restored);
        let err = apply_staged_update_with_hooks(
            &staged,
            &cur_exe,
            true,
            || restored_cb.store(true, Ordering::SeqCst),
            |_src, _dst| Err(io::Error::new(io::ErrorKind::Other, "disk full")),
            |_exe, _args| Ok(()),
        );
        assert!(err.is_err());
        assert!(restored.load(Ordering::SeqCst));
        assert_eq!(fs::read(&cur_exe).unwrap(), old_bytes);
        assert!(!old_binary_path(&cur_exe).exists());

        // 2. Happy path replaces target, creates .old, calls restore_gpu, spawns with --after-update --elevated
        let spawned_args = Arc::new(Mutex::new(Vec::<String>::new()));
        let spawned_cb = Arc::clone(&spawned_args);
        apply_staged_update_with_hooks(
            &staged,
            &cur_exe,
            true,
            || {},
            |src, dst| {
                fs::copy(src, dst)?;
                Ok(())
            },
            |_exe, args| {
                *spawned_cb.lock().unwrap() = args.iter().map(|s| s.to_string()).collect();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fs::read(&cur_exe).unwrap(), new_bytes);
        assert_eq!(fs::read(old_binary_path(&cur_exe)).unwrap(), old_bytes);
        assert_eq!(
            *spawned_args.lock().unwrap(),
            vec!["--after-update", "--elevated"]
        );

        // 3. Startup cleanup removes .old and staging directory
        let staging_dir = dir.0.join("updates");
        fs::create_dir_all(&staging_dir).unwrap();
        cleanup_old_binary(&cur_exe, Some(&staging_dir));
        assert!(!old_binary_path(&cur_exe).exists());
        assert!(!staging_dir.exists());
    }
}
