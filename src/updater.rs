//! Automatic GitHub Releases updater, changelog parser, CNG SHA-256 verifier,
//! and post-exit Inno Setup installer launcher for LVZ.

use std::ffi::c_void;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::LVZ_PUBLIC_USER_AGENT;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/xomno01/LVZ/releases/latest";
pub const GITHUB_RELEASES_PAGE_URL: &str = "https://github.com/xomno01/LVZ/releases";
pub const MAX_INSTALLER_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RELEASE_JSON_BYTES: usize = 1024 * 1024;
const MAX_CHANGELOG_LINES: usize = 80;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const PROGRESS_EMIT_BYTES: u64 = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangelogLine {
    Heading(String),
    Bullet(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub title: String,
    pub published_at: String,
    pub html_url: String,
    pub body_markdown: String,
    pub changelog_lines: Vec<ChangelogLine>,
    pub short_highlight: String,
    pub asset_name: String,
    pub download_url: String,
    pub asset_size: u64,
    pub sha256_hex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallMode {
    Installed { dir: PathBuf },
    Portable,
}

#[derive(Debug, Clone)]
pub struct PendingUpdateLaunch {
    pub installer_path: PathBuf,
    pub install_mode: InstallMode,
    pub profile_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    Available(Box<UpdateReleaseInfo>),
    UpToDate {
        current_version: String,
        latest_tag: String,
    },
}

/// Parses strict `X.Y.Z` (or `vX.Y.Z` / `vX.Y.Z+build`) semver strings.
/// Rejects prerelease suffixes (`-alpha`, `-rc.1`) so stable users stay on stable releases.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let no_prefix = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let no_build = no_prefix.split('+').next()?.trim();
    if no_build.is_empty() || no_build.contains('-') {
        return None;
    }
    let mut parts = no_build.split('.');
    let major = parse_ascii_u64(parts.next()?)?;
    let minor = parse_ascii_u64(parts.next()?)?;
    let patch = parse_ascii_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn parse_ascii_u64(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

pub fn is_newer_version(remote: &str, current: &str) -> bool {
    match (parse_semver(remote), parse_semver(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

pub fn is_allowed_github_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "api.github.com"
        || host == "github.com"
        || host.ends_with(".githubusercontent.com")
}

pub fn parse_sha256_digest(raw: &str) -> Option<String> {
    let t = raw.trim();
    let hex_part = t
        .strip_prefix("sha256:")
        .or_else(|| t.strip_prefix("SHA256:"))
        .unwrap_or(t)
        .trim();
    if hex_part.len() == 64 && hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex_part.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn format_published_at(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return dt
            .with_timezone(&chrono::Local)
            .format("%d/%m/%Y %H:%M")
            .to_string();
    }
    trimmed.to_string()
}

fn strip_inline_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close_bracket) = chars[i + 1..].iter().position(|&c| c == ']') {
                let close_idx = i + 1 + close_bracket;
                if close_idx + 1 < chars.len() && chars[close_idx + 1] == '(' {
                    if let Some(close_paren) =
                        chars[close_idx + 2..].iter().position(|&c| c == ')')
                    {
                        let label: String = chars[i + 1..close_idx].iter().collect();
                        out.push_str(&label);
                        i = close_idx + 2 + close_paren + 1;
                        continue;
                    }
                }
            }
        }
        if (chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '*')
            || (chars[i] == '_' && i + 1 < chars.len() && chars[i + 1] == '_')
        {
            i += 2;
            continue;
        }
        if chars[i] == '`' {
            i += 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_numbered_list_prefix(s: &str) -> Option<&str> {
    let mut digits = 0usize;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else {
            break;
        }
    }
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &s[digits..];
    rest.strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))
        .map(str::trim_start)
}

pub fn parse_changelog_lines(body: &str) -> Vec<ChangelogLine> {
    let normalized = body.replace("\r\n", "\n");
    let mut lines: Vec<ChangelogLine> = Vec::new();
    let mut in_comment = false;

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if in_comment {
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if trimmed.starts_with("```")
            || trimmed.chars().all(|c| c == '-' || c == '*' || c == '_') && trimmed.len() >= 3
        {
            continue;
        }

        if let Some(heading_raw) = trimmed
            .strip_prefix("#### ")
            .or_else(|| trimmed.strip_prefix("### "))
            .or_else(|| trimmed.strip_prefix("## "))
            .or_else(|| trimmed.strip_prefix("# "))
        {
            let clean = strip_inline_markdown(heading_raw);
            if !clean.is_empty() {
                lines.push(ChangelogLine::Heading(clean));
            }
        } else if let Some(bullet_raw) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
            .or_else(|| strip_numbered_list_prefix(trimmed))
        {
            let clean = strip_inline_markdown(bullet_raw);
            if !clean.is_empty() {
                lines.push(ChangelogLine::Bullet(clean));
            }
        } else {
            let clean = strip_inline_markdown(trimmed);
            if !clean.is_empty() {
                lines.push(ChangelogLine::Text(clean));
            }
        }

        if lines.len() >= MAX_CHANGELOG_LINES {
            lines.push(ChangelogLine::Text(
                "… (Xem chi tiết đầy đủ trên trang GitHub Releases)".to_string(),
            ));
            break;
        }
    }

    if lines.is_empty() {
        lines.push(ChangelogLine::Text(
            "Bản phát hành mới từ GitHub Releases.".to_string(),
        ));
    }
    lines
}

fn clamp_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

pub fn extract_short_highlight(lines: &[ChangelogLine]) -> String {
    if let Some(ChangelogLine::Bullet(b)) = lines
        .iter()
        .find(|l| matches!(l, ChangelogLine::Bullet(s) if !s.trim().is_empty()))
    {
        return clamp_chars(b, 88);
    }
    if let Some(first) = lines.iter().find_map(|l| match l {
        ChangelogLine::Text(s) | ChangelogLine::Heading(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    }) {
        return clamp_chars(first, 88);
    }
    String::new()
}

pub fn parse_github_release_json(
    json_text: &str,
    current_version: &str,
) -> Result<UpdateCheckOutcome, String> {
    let v: serde_json::Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Dữ liệu phát hành GitHub không hợp lệ: {e}"))?;

    let draft = v.get("draft").and_then(|x| x.as_bool()).unwrap_or(false);
    let prerelease = v
        .get("prerelease")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    let tag_name = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if draft || prerelease {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_version.to_string(),
            latest_tag: tag_name,
        });
    }

    let Some((maj, min, pat)) = parse_semver(&tag_name) else {
        return Err(format!(
            "Tag phát hành trên GitHub không đúng chuẩn phiên bản: {tag_name}"
        ));
    };
    let version = format!("{maj}.{min}.{pat}");
    if !is_newer_version(&version, current_version) {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current_version.to_string(),
            latest_tag: tag_name,
        });
    }

    let assets = v
        .get("assets")
        .and_then(|x| x.as_array())
        .ok_or_else(|| format!("Bản phát hành {tag_name} chưa có danh sách file cài đặt."))?;

    let exact_name_lower = format!("lvz-setup-{version}-x64.exe");
    let asset = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(&exact_name_lower))
        })
        .or_else(|| {
            assets.iter().find(|a| {
                a.get("name").and_then(|n| n.as_str()).is_some_and(|n| {
                    let lower = n.trim().to_ascii_lowercase();
                    lower.starts_with("lvz-setup-") && lower.ends_with("-x64.exe")
                })
            })
        })
        .ok_or_else(|| {
            format!("Bản phát hành {tag_name} chưa có bộ cài Windows x64 (LVZ-Setup-{version}-x64.exe).")
        })?;

    let asset_name = asset
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let download_url = asset
        .get("browser_download_url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !is_allowed_github_url(&download_url) {
        return Err("URL tải bộ cài không thuộc tên miền GitHub hợp lệ.".to_string());
    }
    let asset_size = asset.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
    if asset_size == 0 || asset_size > MAX_INSTALLER_BYTES {
        return Err(format!(
            "Kích thước bộ cài {asset_name} không hợp lệ ({asset_size} bytes)."
        ));
    }

    let sha256_hex = asset
        .get("digest")
        .and_then(|x| x.as_str())
        .and_then(parse_sha256_digest);

    let title_raw = v
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    let title = if title_raw.is_empty() {
        format!("LVZ v{version}")
    } else {
        title_raw.to_string()
    };
    let html_url_raw = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    let html_url = if is_allowed_github_url(html_url_raw) {
        html_url_raw.to_string()
    } else {
        GITHUB_RELEASES_PAGE_URL.to_string()
    };
    let published_at = v
        .get("published_at")
        .and_then(|x| x.as_str())
        .map(format_published_at)
        .unwrap_or_default();
    let body_markdown = v
        .get("body")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let changelog_lines = parse_changelog_lines(&body_markdown);
    let short_highlight = extract_short_highlight(&changelog_lines);

    Ok(UpdateCheckOutcome::Available(Box::new(UpdateReleaseInfo {
        version,
        tag_name,
        title,
        published_at,
        html_url,
        body_markdown,
        changelog_lines,
        short_highlight,
        asset_name,
        download_url,
        asset_size,
        sha256_hex,
    })))
}

pub fn build_update_http_client(timeout: Duration) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(LVZ_PUBLIC_USER_AGENT),
    );
    let mut builder = reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(12))
        .timeout(timeout);
    if let Ok(cert_path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&cert_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    builder.build().expect("update reqwest client build")
}

pub async fn fetch_latest_release_json(http: &reqwest::Client) -> Result<String, String> {
    let mut last_resp: Option<reqwest::Response> = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        let mut req = http
            .get(GITHUB_LATEST_RELEASE_API)
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if attempt > 0 {
            req = req.header(reqwest::header::CONNECTION, "close");
        }
        match req.send().await {
            Ok(resp) => {
                let st = resp.status().as_u16();
                if attempt == 0 && matches!(st, 502..=504) {
                    continue;
                }
                last_resp = Some(resp);
                break;
            }
            Err(e) => {
                if attempt == 0 {
                    continue;
                }
                return Err(format!("Không thể kết nối GitHub Releases: {e}"));
            }
        }
    }
    let resp = last_resp
        .ok_or_else(|| "Không thể kết nối GitHub Releases.".to_string())?;

    let status = resp.status();
    if status.as_u16() == 403 || status.as_u16() == 429 {
        return Err(
            "GitHub API đang giới hạn tần suất (rate limit). Hãy thử lại sau ít phút."
                .to_string(),
        );
    }
    if status.as_u16() == 404 {
        return Err("Chưa tìm thấy bản phát hành chính thức nào trên GitHub.".to_string());
    }
    if !status.is_success() {
        return Err(format!("GitHub API trả về lỗi HTTP {status}."));
    }

    if let Some(len) = resp.content_length() {
        if len > MAX_RELEASE_JSON_BYTES as u64 {
            return Err("Phản hồi JSON từ GitHub Releases vượt quá giới hạn an toàn.".to_string());
        }
    }

    let bytes = read_limited_bytes(resp, MAX_RELEASE_JSON_BYTES).await?;
    std::str::from_utf8(&bytes)
        .map(str::to_string)
        .map_err(|_| "Phản hồi GitHub Releases không phải UTF-8 hợp lệ.".to_string())
}

pub async fn check_latest_release(
    http: &reqwest::Client,
    current_version: &str,
) -> Result<UpdateCheckOutcome, String> {
    let json_text = fetch_latest_release_json(http).await?;
    parse_github_release_json(&json_text, current_version)
}

async fn read_limited_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Lỗi đọc dữ liệu từ GitHub: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Dữ liệu phản hồi từ GitHub vượt quá giới hạn an toàn.".to_string());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

// =========================================================================
// Native Windows CNG SHA-256 (zero external crate dependencies)
// =========================================================================

const BCRYPT_SHA256_ALGORITHM: &[u16] = &[
    b'S' as u16, b'H' as u16, b'A' as u16, b'2' as u16, b'5' as u16, b'6' as u16, 0,
];
const BCRYPT_OBJECT_LENGTH: &[u16] = &[
    b'O' as u16, b'b' as u16, b'j' as u16, b'e' as u16, b'c' as u16, b't' as u16, b'L' as u16,
    b'e' as u16, b'n' as u16, b'g' as u16, b't' as u16, b'h' as u16, 0,
];

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptOpenAlgorithmProvider(
        ph_algorithm: *mut *mut c_void,
        psz_alg_id: *const u16,
        psz_implementation: *const u16,
        dw_flags: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(h_algorithm: *mut c_void, dw_flags: u32) -> i32;
    fn BCryptGetProperty(
        h_object: *mut c_void,
        psz_property: *const u16,
        pb_output: *mut u8,
        cb_output: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptCreateHash(
        h_algorithm: *mut c_void,
        ph_hash: *mut *mut c_void,
        pb_hash_object: *mut u8,
        cb_hash_object: u32,
        pb_secret: *const u8,
        cb_secret: u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptHashData(
        h_hash: *mut c_void,
        pb_input: *const u8,
        cb_input: u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptFinishHash(
        h_hash: *mut c_void,
        pb_output: *mut u8,
        cb_output: u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptDestroyHash(h_hash: *mut c_void) -> i32;
}

pub struct Sha256Hasher {
    hash_handle: *mut c_void,
    _hash_object: Box<[u8]>,
    alg_handle: *mut c_void,
}

impl Drop for Sha256Hasher {
    fn drop(&mut self) {
        unsafe {
            if !self.hash_handle.is_null() {
                BCryptDestroyHash(self.hash_handle);
                self.hash_handle = ptr::null_mut();
            }
            if !self.alg_handle.is_null() {
                BCryptCloseAlgorithmProvider(self.alg_handle, 0);
                self.alg_handle = ptr::null_mut();
            }
        }
    }
}

impl Sha256Hasher {
    pub fn new() -> Result<Self, String> {
        let mut alg_handle: *mut c_void = ptr::null_mut();
        let st = unsafe {
            BCryptOpenAlgorithmProvider(
                &mut alg_handle,
                BCRYPT_SHA256_ALGORITHM.as_ptr(),
                ptr::null(),
                0,
            )
        };
        if st < 0 || alg_handle.is_null() {
            return Err(format!("BCryptOpenAlgorithmProvider(SHA256) lỗi: 0x{st:08x}"));
        }

        let mut obj_len_bytes = [0u8; 4];
        let mut cb_res = 0u32;
        let st_prop = unsafe {
            BCryptGetProperty(
                alg_handle,
                BCRYPT_OBJECT_LENGTH.as_ptr(),
                obj_len_bytes.as_mut_ptr(),
                obj_len_bytes.len() as u32,
                &mut cb_res,
                0,
            )
        };
        if st_prop < 0 || cb_res != 4 {
            unsafe { BCryptCloseAlgorithmProvider(alg_handle, 0) };
            return Err(format!("BCryptGetProperty(ObjectLength) lỗi: 0x{st_prop:08x}"));
        }
        let obj_len = u32::from_le_bytes(obj_len_bytes);
        let mut hash_object = vec![0u8; obj_len.max(1) as usize].into_boxed_slice();
        let mut hash_handle: *mut c_void = ptr::null_mut();
        let st_create = unsafe {
            BCryptCreateHash(
                alg_handle,
                &mut hash_handle,
                hash_object.as_mut_ptr(),
                hash_object.len() as u32,
                ptr::null(),
                0,
                0,
            )
        };
        if st_create < 0 || hash_handle.is_null() {
            unsafe { BCryptCloseAlgorithmProvider(alg_handle, 0) };
            return Err(format!("BCryptCreateHash(SHA256) lỗi: 0x{st_create:08x}"));
        }

        Ok(Self {
            hash_handle,
            _hash_object: hash_object,
            alg_handle,
        })
    }

    pub fn update(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(u32::MAX as usize) {
            if chunk.is_empty() {
                continue;
            }
            let st = unsafe {
                BCryptHashData(self.hash_handle, chunk.as_ptr(), chunk.len() as u32, 0)
            };
            if st < 0 {
                return Err(format!("BCryptHashData(SHA256) lỗi: 0x{st:08x}"));
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<String, String> {
        let mut digest = [0u8; 32];
        let st = unsafe { BCryptFinishHash(self.hash_handle, digest.as_mut_ptr(), 32, 0) };
        if st < 0 {
            return Err(format!("BCryptFinishHash(SHA256) lỗi: 0x{st:08x}"));
        }
        // Zero sensitive state / destroy early inside drop via `self` going out of scope.
        let _ = &mut self;
        Ok(hex::encode(digest))
    }
}

#[cfg(test)]
pub fn sha256_bytes(data: &[u8]) -> Result<String, String> {
    let mut h = Sha256Hasher::new()?;
    h.update(data)?;
    h.finish()
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("Không mở được file để kiểm tra SHA-256: {e}"))?;
    let mut h = Sha256Hasher::new()?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Lỗi đọc file kiểm tra SHA-256: {e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n])?;
    }
    h.finish()
}

// =========================================================================
// Safe Download, Atomic Replace & Post-Exit Inno Setup Handoff
// =========================================================================

pub fn safe_installer_filename(version: &str) -> Result<String, String> {
    let (maj, min, pat) = parse_semver(version)
        .ok_or_else(|| format!("Phiên bản cập nhật không hợp lệ: {version}"))?;
    Ok(format!("LVZ-Setup-{maj}.{min}.{pat}-x64.exe"))
}

pub fn updates_cache_dir() -> PathBuf {
    std::env::temp_dir().join("LVZ-Updates")
}

pub fn has_pe_mz_header(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic).is_ok() && magic == *b"MZ"
}

pub fn verify_existing_installer(
    path: &Path,
    expected_size: u64,
    expected_sha256: Option<&str>,
) -> Result<bool, String> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_INSTALLER_BYTES {
        return Ok(false);
    }
    if expected_size > 0 && meta.len() != expected_size {
        return Ok(false);
    }
    if !has_pe_mz_header(path) {
        return Ok(false);
    }
    if let Some(expected_hex) = expected_sha256 {
        let actual = sha256_file(path)?;
        return Ok(actual.eq_ignore_ascii_case(expected_hex));
    }
    Ok(true)
}

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(
        lp_existing_file_name: *const u16,
        lp_new_file_name: *const u16,
        dw_flags: u32,
    ) -> i32;
}

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

fn to_wide_null(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    wide
}

fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), String> {
    let src_w = to_wide_null(src);
    let dst_w = to_wide_null(dst);
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        Err(format!(
            "Không thể lưu file cài đặt cập nhật: {}",
            std::io::Error::last_os_error()
        ))
    }
}

pub struct VerifiedDownloadTarget {
    pub download_url: String,
    pub final_path: PathBuf,
    pub expected_size: u64,
    pub sha256_hex: Option<String>,
}

pub async fn download_verified_github_pe<F>(
    http: &reqwest::Client,
    target: &VerifiedDownloadTarget,
    cancelled: &AtomicBool,
    on_progress: F,
) -> Result<(PathBuf, bool), String>
where
    F: Fn(u64, u64) + Send,
{
    if cancelled.load(Ordering::Acquire) {
        return Err("Đã hủy tải xuống.".to_string());
    }
    if !is_allowed_github_url(&target.download_url) {
        return Err("URL tải về không thuộc tên miền GitHub hợp lệ.".to_string());
    }

    let final_path = target.final_path.clone();
    let Some(parent_dir) = final_path.parent() else {
        return Err("Đường dẫn lưu tệp không hợp lệ.".to_string());
    };
    let file_name = final_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Tên tệp đích không hợp lệ.".to_string())?;
    std::fs::create_dir_all(parent_dir)
        .map_err(|e| format!("Không thể tạo thư mục đích: {e}"))?;
    let part_path = parent_dir.join(format!("{file_name}.part"));

    if verify_existing_installer(&final_path, target.expected_size, target.sha256_hex.as_deref())
        .unwrap_or(false)
    {
        let sz = target.expected_size.max(
            std::fs::metadata(&final_path)
                .map(|m| m.len())
                .unwrap_or(0),
        );
        on_progress(sz, sz);
        return Ok((final_path, target.sha256_hex.is_some()));
    }

    let mut current_url = target.download_url.clone();
    let mut hops = 0usize;
    let mut resp = loop {
        if cancelled.load(Ordering::Acquire) {
            return Err("Đã hủy tải xuống.".to_string());
        }
        let r = http
            .get(&current_url)
            .header(reqwest::header::ACCEPT, "application/octet-stream")
            .send()
            .await
            .map_err(|e| format!("Không thể tải xuống từ GitHub: {e}"))?;
        let status = r.status();
        if status.is_redirection() {
            if hops >= 6 {
                return Err("Quá nhiều chuyển hướng khi tải xuống từ GitHub.".to_string());
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "Phản hồi chuyển hướng tải xuống thiếu Location.".to_string())?;
            let base = url::Url::parse(&current_url)
                .map_err(|e| format!("URL tải xuống không hợp lệ: {e}"))?;
            let next_url = base
                .join(loc.trim())
                .map_err(|e| format!("URL chuyển hướng không hợp lệ: {e}"))?
                .to_string();
            if !is_allowed_github_url(&next_url) {
                return Err("Từ chối chuyển hướng tải xuống ra ngoài tên miền GitHub.".to_string());
            }
            current_url = next_url;
            hops += 1;
            continue;
        }
        if !status.is_success() {
            return Err(format!("Tải xuống thất bại (HTTP {status})."));
        }
        break r;
    };

    if let Some(cl) = resp.content_length() {
        if cl > MAX_INSTALLER_BYTES {
            return Err("Kích thước tệp tải về vượt giới hạn cho phép.".to_string());
        }
    }

    let total_expected = target
        .expected_size
        .max(resp.content_length().unwrap_or(0));

    let part_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&part_path)
        .map_err(|e| format!("Không mở được file tạm để tải: {e}"))?;
    let mut writer = BufWriter::new(part_file);
    let mut downloaded: u64 = 0;
    let mut magic_len: usize = 0;
    let mut magic_bytes = [0u8; 2];
    let mut last_emit_at = Instant::now();
    let mut last_emit_bytes: u64 = 0;

    on_progress(0, total_expected);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối tải xuống bị gián đoạn: {e}"))?
    {
        if cancelled.load(Ordering::Acquire) {
            return Err("Đã hủy tải xuống.".to_string());
        }
        let next_total = downloaded.saturating_add(chunk.len() as u64);
        if next_total > MAX_INSTALLER_BYTES {
            return Err("Dữ liệu tải xuống vượt quá giới hạn an toàn.".to_string());
        }
        for &b in chunk.iter().take(2_usize.saturating_sub(magic_len)) {
            magic_bytes[magic_len] = b;
            magic_len += 1;
        }
        writer
            .write_all(&chunk)
            .map_err(|e| format!("Lỗi ghi dữ liệu xuống đĩa: {e}"))?;
        downloaded = next_total;

        if downloaded.saturating_sub(last_emit_bytes) >= PROGRESS_EMIT_BYTES
            || last_emit_at.elapsed() >= PROGRESS_EMIT_INTERVAL
        {
            on_progress(downloaded, total_expected.max(downloaded));
            last_emit_bytes = downloaded;
            last_emit_at = Instant::now();
        }
    }

    writer
        .flush()
        .map_err(|e| format!("Lỗi đồng bộ file xuống đĩa: {e}"))?;
    let inner_file = writer
        .into_inner()
        .map_err(|e| format!("Lỗi đóng bộ đệm ghi file: {e}"))?;
    let _ = inner_file.sync_all();
    drop(inner_file);

    if downloaded == 0 || magic_len < 2 || magic_bytes != *b"MZ" {
        return Err("File tải về không phải tệp thực thi Windows (.exe) hợp lệ.".to_string());
    }
    if target.expected_size > 0 && downloaded != target.expected_size {
        return Err(format!(
            "Kích thước tệp không khớp (nhận {downloaded} bytes, mong đợi {} bytes).",
            target.expected_size
        ));
    }

    if let Some(expected_sha256) = &target.sha256_hex {
        let verify_path = part_path.clone();
        let actual_sha256 = tokio::task::spawn_blocking(move || sha256_file(&verify_path))
            .await
            .map_err(|e| format!("Lỗi tác vụ kiểm tra SHA-256: {e}"))??;
        if !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
            return Err(
                "Kiểm tra toàn vẹn SHA-256 thất bại! File tải về không khớp với bản phát hành trên GitHub."
                    .to_string(),
            );
        }
    }

    atomic_replace_file(&part_path, &final_path)?;
    on_progress(downloaded, total_expected.max(downloaded));
    Ok((final_path, target.sha256_hex.is_some()))
}

pub async fn download_and_verify_installer<F>(
    http: &reqwest::Client,
    release: &UpdateReleaseInfo,
    cancelled: &AtomicBool,
    on_progress: F,
) -> Result<(PathBuf, bool), String>
where
    F: Fn(u64, u64) + Send,
{
    let filename = safe_installer_filename(&release.version)?;
    let target = VerifiedDownloadTarget {
        download_url: release.download_url.clone(),
        final_path: updates_cache_dir().join(filename),
        expected_size: release.asset_size,
        sha256_hex: release.sha256_hex.clone(),
    };
    download_verified_github_pe(http, &target, cancelled, on_progress).await
}

fn normalize_win_path_str(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

pub fn detect_install_mode_for_exe(exe_path: &Path, local_app_data: Option<&Path>) -> InstallMode {
    let Some(exe_dir) = exe_path.parent() else {
        return InstallMode::Portable;
    };
    if exe_dir.join("unins000.exe").is_file() {
        return InstallMode::Installed {
            dir: exe_dir.to_path_buf(),
        };
    }
    if let Some(lad) = local_app_data {
        let expected_dir = lad.join("Programs").join("LVZ");
        if normalize_win_path_str(exe_dir) == normalize_win_path_str(&expected_dir) {
            return InstallMode::Installed {
                dir: exe_dir.to_path_buf(),
            };
        }
    }
    InstallMode::Portable
}

pub fn detect_current_install_mode() -> InstallMode {
    let Ok(exe_path) = std::env::current_exe() else {
        return InstallMode::Portable;
    };
    let lad = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    detect_install_mode_for_exe(&exe_path, lad.as_deref())
}

pub fn sanitize_profile_arg(profile: Option<&str>) -> Option<String> {
    let trimmed = profile?.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(trimmed.to_string())
    } else {
        None
    }
}

pub fn build_installer_args(launch: &PendingUpdateLaunch) -> Vec<String> {
    match &launch.install_mode {
        InstallMode::Installed { dir } => {
            let mut args = vec![
                "/SP-".to_string(),
                "/SILENT".to_string(),
                "/SUPPRESSMSGBOXES".to_string(),
                "/NORESTART".to_string(),
                "/CLOSEAPPLICATIONS".to_string(),
                format!("/DIR={}", dir.display()),
                "/LVZ_AUTOUPDATE=1".to_string(),
            ];
            if let Some(prof) = sanitize_profile_arg(launch.profile_name.as_deref()) {
                args.push(format!("/LVZ_PROFILE={prof}"));
            }
            args
        }
        InstallMode::Portable => Vec::new(),
    }
}

pub fn launch_installer_after_exit(launch: &PendingUpdateLaunch) -> Result<(), String> {
    if !launch.installer_path.is_file() || !has_pe_mz_header(&launch.installer_path) {
        return Err(format!(
            "Không tìm thấy bộ cài hợp lệ tại: {}",
            launch.installer_path.display()
        ));
    }
    let args = build_installer_args(launch);
    std::process::Command::new(&launch.installer_path)
        .args(&args)
        .spawn()
        .map_err(|e| format!("Không thể khởi chạy bộ cài đặt cập nhật: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_semver("v0.11.0"), Some((0, 11, 0)));
        assert_eq!(parse_semver("V1.2.3+meta"), Some((1, 2, 3)));
        assert_eq!(parse_semver("v0.11.0-beta.1"), None);
        assert_eq!(parse_semver("v0.11"), None);
        assert_eq!(parse_semver(""), None);

        assert!(is_newer_version("v0.10.3", "0.10.2"));
        assert!(is_newer_version("v0.11.0", "0.10.2"));
        assert!(is_newer_version("v1.0.0", "0.99.99"));
        assert!(!is_newer_version("v0.10.2", "0.10.2"));
        assert!(!is_newer_version("v0.10.1", "0.10.2"));
        assert!(!is_newer_version("v0.11.0-rc1", "0.10.2"));
    }

    #[test]
    fn github_url_allowlist_checks() {
        assert!(is_allowed_github_url(
            "https://api.github.com/repos/xomno01/LVZ/releases/latest"
        ));
        assert!(is_allowed_github_url(
            "https://github.com/xomno01/LVZ/releases/download/v0.10.2/LVZ-Setup-0.10.2-x64.exe"
        ));
        assert!(is_allowed_github_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(is_allowed_github_url(
            "https://objects.githubusercontent.com/github-production-release-asset/123"
        ));

        assert!(!is_allowed_github_url(
            "http://github.com/xomno01/LVZ/releases/latest"
        ));
        assert!(!is_allowed_github_url("https://github.com.evil.com/x.exe"));
        assert!(!is_allowed_github_url("https://evil-github.com/x.exe"));
        assert!(!is_allowed_github_url(
            "https://user@github.com/xomno01/LVZ"
        ));
    }

    #[test]
    fn windows_cng_sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_bytes(b"").unwrap(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h = Sha256Hasher::new().unwrap();
        h.update(b"abcdbcdecdefdefgefghfghighijhijk").unwrap();
        h.update(b"ijkljklmklmnlmnomnopnopq").unwrap();
        assert_eq!(
            h.finish().unwrap(),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn parse_github_release_json_extracts_asset_digest_and_changelog() {
        let newer_json = r###"{
          "tag_name": "v0.11.0",
          "name": "LVZ v0.11.0 — Auto Update",
          "draft": false,
          "prerelease": false,
          "published_at": "2026-12-10T16:10:00Z",
          "html_url": "https://github.com/xomno01/LVZ/releases/tag/v0.11.0",
          "body": "## Điểm mới\n- Tự động dò bản cập nhật từ **GitHub Releases**\n- Xem log thay đổi qua `Cập nhật` trên thanh bên\n",
          "assets": [
            {
              "name": "LVZ-Setup-0.11.0-x64.exe",
              "size": 5600123,
              "digest": "sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
              "browser_download_url": "https://github.com/xomno01/LVZ/releases/download/v0.11.0/LVZ-Setup-0.11.0-x64.exe"
            }
          ]
        }"###;
        let out = parse_github_release_json(newer_json, "0.10.2").expect("parse ok");
        let UpdateCheckOutcome::Available(rel) = out else {
            panic!("expected Available");
        };
        assert_eq!(rel.version, "0.11.0");
        assert_eq!(rel.tag_name, "v0.11.0");
        assert_eq!(rel.asset_name, "LVZ-Setup-0.11.0-x64.exe");
        assert_eq!(rel.asset_size, 5600123);
        assert_eq!(
            rel.sha256_hex.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert!(matches!(
            rel.changelog_lines.first(),
            Some(ChangelogLine::Heading(h)) if h == "Điểm mới"
        ));
        assert!(rel.short_highlight.contains("Tự động dò bản cập nhật"));

        let same_out = parse_github_release_json(newer_json, "0.11.0").expect("same ver");
        assert!(matches!(same_out, UpdateCheckOutcome::UpToDate { .. }));

        let draft_json = r#"{
          "tag_name": "v9.9.9",
          "draft": true,
          "prerelease": false,
          "assets": []
        }"#;
        assert!(matches!(
            parse_github_release_json(draft_json, "0.10.2").unwrap(),
            UpdateCheckOutcome::UpToDate { .. }
        ));

        let bad_host_json = r#"{
          "tag_name": "v0.11.0",
          "draft": false,
          "prerelease": false,
          "assets": [{
            "name": "LVZ-Setup-0.11.0-x64.exe",
            "size": 1000,
            "browser_download_url": "https://evil.example.com/LVZ-Setup-0.11.0-x64.exe"
          }]
        }"#;
        assert!(parse_github_release_json(bad_host_json, "0.10.2").is_err());
    }

    #[test]
    fn changelog_markdown_cleaner_formats_headings_and_bullets() {
        let md = "### Sửa lỗi\r\n* Sửa **Lightbox** [chi tiết](https://github.com/xomno01/LVZ)\r\n---\r\n1. Bổ sung `Ctrl+K`\r\n<!-- hidden -->\r\n";
        let lines = parse_changelog_lines(md);
        assert_eq!(
            lines,
            vec![
                ChangelogLine::Heading("Sửa lỗi".to_string()),
                ChangelogLine::Bullet("Sửa Lightbox chi tiết".to_string()),
                ChangelogLine::Bullet("Bổ sung Ctrl+K".to_string()),
            ]
        );
    }

    #[test]
    fn install_mode_detection_and_cli_args() {
        let local_app_data = Path::new(r"C:\Users\tester\AppData\Local");
        let installed_exe = Path::new(r"C:\Users\tester\AppData\Local\Programs\LVZ\LVZ.exe");
        assert_eq!(
            detect_install_mode_for_exe(installed_exe, Some(local_app_data)),
            InstallMode::Installed {
                dir: PathBuf::from(r"C:\Users\tester\AppData\Local\Programs\LVZ"),
            }
        );

        let portable_exe = Path::new(r"C:\Projects\LVZ\target\release\LVZ.exe");
        assert_eq!(
            detect_install_mode_for_exe(portable_exe, Some(local_app_data)),
            InstallMode::Portable
        );

        assert_eq!(sanitize_profile_arg(Some("acc_2-ok")), Some("acc_2-ok".to_string()));
        assert_eq!(sanitize_profile_arg(Some("bad\"arg")), None);
        assert_eq!(sanitize_profile_arg(Some(" ")), None);

        let args = build_installer_args(&PendingUpdateLaunch {
            installer_path: PathBuf::from(r"C:\Temp\LVZ-Setup-0.11.0-x64.exe"),
            install_mode: InstallMode::Installed {
                dir: PathBuf::from(r"C:\Users\tester\AppData\Local\Programs\LVZ"),
            },
            profile_name: Some("work1".to_string()),
        });
        assert!(args.contains(&"/SILENT".to_string()));
        assert!(args.contains(&"/LVZ_AUTOUPDATE=1".to_string()));
        assert!(args.contains(&"/LVZ_PROFILE=work1".to_string()));
        assert!(args
            .iter()
            .any(|a| a == r"/DIR=C:\Users\tester\AppData\Local\Programs\LVZ"));

        let portable_args = build_installer_args(&PendingUpdateLaunch {
            installer_path: PathBuf::from(r"C:\Temp\LVZ-Setup-0.11.0-x64.exe"),
            install_mode: InstallMode::Portable,
            profile_name: None,
        });
        assert!(portable_args.is_empty());
    }
}
