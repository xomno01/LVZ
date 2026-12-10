//! Async Zalo 26.11.20.3672 protocol worker:
//! - QR login & session restore (`getLoginInfo` + `send2me_id`)
//! - Self profile (`/api/social/profile/me-v2`)
//! - Friends, Groups, Cloud của tôi (`send2me_id`), Pinned chats (`/api/pinconvers/list`),
//!   Unread marks (`/api/conv/getUnreadMark`), Preload Last Messages (`/api/preloadconvers/get-last-msgs`),
//!   Unknown profile resolution (`/api/social/friend/getprofiles/v2`),
//!   Cloud recent history (`/api/cm/getrecentv2`)
//! - Send text, photo (`/api/message/photo`, `/api/group/sendpt`), file (`/api/message/asyncfile/upload`, `/api/message/asyncfile/msg`),
//!   quote/reply, reaction, undo/recall, typing, and seen status
//! - WebSocket realtime + `qCmds` & `ctrl_qCmds` offline queue pull + OS notification events

use crate::config::{
    ws_cmd::{self, NONE_IDS_QUEUES},
    ws_sub, API_TYPE, API_VERSION, AUTH_DOMAIN, DEFAULT_CHAT_DOMAIN, DEFAULT_CONVERSATION_DOMAIN,
    DEFAULT_FILE_DOMAIN, DEFAULT_FRIEND_DOMAIN, DEFAULT_GROUP_CLOUD_DOMAIN, DEFAULT_GROUP_DOMAIN,
    DEFAULT_LABEL_DOMAIN, DEFAULT_MEDIA_STORE_DOMAIN, DEFAULT_MEDIA_STORE_SEND2ME_DOMAIN,
    DEFAULT_PROFILE_DOMAIN, DEFAULT_REACTION_DOMAIN, DEFAULT_STICKER_DOMAIN, USER_AGENT,
};
use crate::crypto::{
    random_hex, session_decode_aes, session_encode_aes, ws_build_frame,
    ws_decrypt_and_decompress, ws_parse_header, ParamsEncryptor,
};
use crate::mobile_sync::{
    convert_cross_msgs_to_chat_messages, decrypt_and_extract_v0, decrypt_and_extract_v2,
    extract_raw_rows_v0, extract_raw_rows_v1_consuming, ExtractV1Stats, RsaSyncKeyPair,
    ZNoiseMap,
};
use crate::models::{
    AppEvent, AuthPhase, ChatMessage, ConvMediaKind, Conversation,
    GroupMemberItem, PhoneLookupUser, QrData, SessionInfo, StickerItem, UiCommand, WsStatus,
};
use crate::storage::{canonical_conv_id, compare_zalo_msg_id, Storage};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use image::{imageops::FilterType, DynamicImage, ImageBuffer, ImageDecoder, ImageFormat, Luma};
use jxl_oxide::integration::JxlDecoder;
use md5::{Digest, Md5};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use qrcode::{Color as QrColor, QrCode};
use reqwest::cookie::CookieStore;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

fn gen_req_id() -> u64 {
    NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    now_ms() / 1000
}

pub fn normalize_ts_ms(raw: i64) -> i64 {
    if raw > 0 && raw < 10_000_000_000 {
        raw * 1000
    } else {
        raw
    }
}

pub fn build_ws_url(base_ws: &str, ts_ms: i64) -> String {
    if let Ok(mut u) = url::Url::parse(base_ws) {
        if u.path().is_empty() {
            u.set_path("/");
        }
        u.query_pairs_mut()
            .append_pair("zpw_ver", &API_VERSION.to_string())
            .append_pair("zpw_type", &API_TYPE.to_string())
            .append_pair("t", &ts_ms.to_string());
        return u.to_string();
    }
    let sep = if base_ws.contains('?') { "&" } else { "?" };
    format!("{base_ws}{sep}zpw_ver={API_VERSION}&zpw_type={API_TYPE}&t={ts_ms}")
}

/// Pure-Rust RFC 7578 `multipart/form-data` builder (zero external multipart crate needed).
pub fn build_multipart_file_body(
    field_name: &str,
    filename: &str,
    content_type: &str,
    bytes: &[u8],
) -> (String, Vec<u8>) {
    let boundary = format!("----ZaloNativeBoundary{}", random_hex(8));
    let safe_name = filename.replace(['"', '\r', '\n'], "_");
    let mut body = Vec::with_capacity(256 + bytes.len());
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"{safe_name}\"\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn mime_for_filename(name: &str) -> &'static str {
    let lower = name.to_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else {
        "application/octet-stream"
    }
}

fn val_to_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn val_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn computer_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Windows-PC".to_string())
}

fn log_file_path() -> PathBuf {
    let data_dir = Storage::data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    data_dir.join("zalo_native.log")
}

static LOG_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

fn append_log_file(line: &str) {
    use std::io::Write;
    let _guard = LOG_LOCK.get_or_init(|| Mutex::new(())).lock().ok();
    let path = log_file_path();
    let truncate = std::fs::metadata(&path)
        .map(|m| m.len() > MAX_LOG_FILE_BYTES)
        .unwrap_or(false);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

fn emit_log(
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
    line: impl AsRef<str>,
) {
    let msg = line.as_ref().to_string();
    println!("{msg}");
    append_log_file(&msg);
    let _ = event_tx.send(AppEvent::Log(msg));
    (repaint)();
}

fn render_qr_png_bytes(qr: &QrData) -> Result<Vec<u8>, String> {
    if !qr.base64_qr.trim().is_empty() {
        let stripped = qr
            .base64_qr
            .trim()
            .strip_prefix("data:image/png;base64,")
            .or_else(|| qr.base64_qr.trim().strip_prefix("data:image/jpeg;base64,"))
            .unwrap_or(qr.base64_qr.trim());
        if let Ok(bytes) = B64.decode(stripped) {
            if !bytes.is_empty() {
                return Ok(bytes);
            }
        }
    }
    if !qr.qr_cnt.trim().is_empty() {
        let code =
            QrCode::new(qr.qr_cnt.as_bytes()).map_err(|e| format!("QR encode err: {e}"))?;
        let modules = code.width();
        let colors = code.to_colors();
        let quiet = 4usize;
        let total = modules + quiet * 2;
        let scale = (240usize / total).max(4);
        let px = (total * scale) as u32;
        let img = ImageBuffer::from_fn(px, px, |x, y| {
            let mx = (x as usize) / scale;
            let my = (y as usize) / scale;
            if mx < quiet || my < quiet || mx >= quiet + modules || my >= quiet + modules {
                Luma([255u8])
            } else {
                let idx = (my - quiet) * modules + (mx - quiet);
                match colors.get(idx) {
                    Some(QrColor::Dark) => Luma([0u8]),
                    _ => Luma([255u8]),
                }
            }
        });
        let dyn_img = DynamicImage::ImageLuma8(img);
        let mut buf = Cursor::new(Vec::new());
        dyn_img
            .write_to(&mut buf, ImageFormat::Png)
            .map_err(|e| format!("QR PNG encode err: {e}"))?;
        return Ok(buf.into_inner());
    }
    Err("Server returned empty base64_qr and qr_cnt".to_string())
}

pub fn make_circular_avatar_rgba(img: DynamicImage, size: u32) -> (usize, usize, Vec<u8>) {
    let resized = img.resize_to_fill(size, size, FilterType::Triangle).to_rgba8();
    let mut raw = resized.into_raw();
    let s = size as f32;
    let center = (s - 1.0) * 0.5;
    let radius = s * 0.5 - 0.5;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * size + x) * 4) as usize;
            if dist > radius + 0.5 {
                raw[idx + 3] = 0;
            } else if dist > radius - 0.5 {
                let factor = (radius + 0.5 - dist).clamp(0.0, 1.0);
                raw[idx + 3] = ((raw[idx + 3] as f32) * factor) as u8;
            }
        }
    }
    (size as usize, size as usize, raw)
}

pub fn resize_media_rgba(img: DynamicImage, max_dim: u32) -> (usize, usize, Vec<u8>) {
    let (w, h) = (img.width(), img.height());
    let scaled = if w > max_dim || h > max_dim {
        img.resize(max_dim, max_dim, FilterType::Triangle)
    } else {
        img
    };
    let rgba = scaled.to_rgba8();
    (rgba.width() as usize, rgba.height() as usize, rgba.into_raw())
}

pub fn parse_sprite_meta(url: &str) -> (&str, u32, u32) {
    let Some((base, frag)) = url.split_once('#') else {
        return (url, 1, 0);
    };
    let mut frames = 1u32;
    let mut dur = 0u32;
    for part in frag.split('&') {
        if let Some(v) = part.strip_prefix("frames=") {
            if let Ok(n) = v.parse::<u32>() {
                frames = n.clamp(1, 64);
            }
        } else if let Some(v) = part.strip_prefix("dur=") {
            if let Ok(d) = v.parse::<u32>() {
                dur = d;
            }
        }
    }
    (base, frames, dur)
}

pub fn resize_sprite_rgba(img: DynamicImage, frames: u32) -> (usize, usize, Vec<u8>) {
    let frames = frames.max(1);
    let (w, h) = (img.width(), img.height());
    let scaled = if h > 130 || w > 4096 {
        let scale = (130.0 / h.max(1) as f32).min(4096.0 / w.max(1) as f32).min(1.0);
        let new_w = ((w as f32 * scale).round() as u32).max(frames);
        let new_h = ((h as f32 * scale).round() as u32).max(1);
        img.resize_exact(new_w, new_h, FilterType::Triangle)
    } else {
        img
    };
    let rgba = scaled.to_rgba8();
    (rgba.width() as usize, rgba.height() as usize, rgba.into_raw())
}

fn normalize_media_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.starts_with("https://") || s.starts_with("http://") {
        Some(s.to_string())
    } else if s.starts_with("//") {
        Some(format!("https:{s}"))
    } else {
        None
    }
}

pub fn is_valid_image_url(raw: &str, exclude_href: &str) -> bool {
    let Some(norm) = normalize_media_url(raw) else {
        return false;
    };
    let ex = exclude_href.trim();
    if !ex.is_empty() && norm == ex {
        return false;
    }
    let path = norm.split(['?', '#']).next().unwrap_or(&norm).to_ascii_lowercase();
    !matches!(
        path.rsplit('.').next(),
        Some("html" | "htm" | "php" | "asp" | "aspx")
    )
}

fn clamp_chars_ellipsis(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

fn collapse_text_lines_clamped(raw: &str, max_chars: usize) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for line in normalized.lines() {
        let t = line.trim();
        if t.is_empty() {
            if !lines.is_empty() && blank_run == 0 {
                lines.push("");
            }
            blank_run += 1;
        } else {
            lines.push(t);
            blank_run = 0;
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    clamp_chars_ellipsis(&lines.join("\n"), max_chars)
}

pub fn format_link_card_storage(
    caption: &str,
    media_title: &str,
    desc: &str,
    href: &str,
) -> String {
    let href_trim = href.trim();
    let cap_raw = caption.trim();
    let cap_stripped = cap_raw
        .strip_prefix("[Liên kết]")
        .map(str::trim)
        .unwrap_or(cap_raw);
    let clean_caption = if cap_stripped.is_empty() || cap_stripped == href_trim {
        String::new()
    } else {
        collapse_text_lines_clamped(cap_stripped, 520)
    };

    let mtitle_raw = media_title.trim();
    let clean_title = if mtitle_raw.is_empty() || mtitle_raw == href_trim || mtitle_raw == clean_caption {
        String::new()
    } else {
        collapse_text_lines_clamped(mtitle_raw, 200)
    };

    let clean_desc_filtered: String = desc
        .replace("\r\n", "\n")
        .lines()
        .map(str::trim)
        .filter(|l| l.is_empty() || (*l != href_trim && *l != clean_title && *l != clean_caption))
        .collect::<Vec<_>>()
        .join("\n");
    let clean_desc = if clean_desc_filtered.is_empty() {
        String::new()
    } else {
        collapse_text_lines_clamped(&clean_desc_filtered, 360)
    };

    let mut meta_parts: Vec<String> = Vec::new();
    if !clean_title.is_empty() {
        meta_parts.push(clean_title);
    }
    if !clean_desc.is_empty() {
        meta_parts.push(clean_desc);
    }

    match (!clean_caption.is_empty(), meta_parts.is_empty()) {
        (true, false) => format!("{clean_caption}\n──\n{}", meta_parts.join("\n")),
        (false, false) => meta_parts.join("\n"),
        (true, true) => clean_caption,
        (false, true) => {
            if !href_trim.is_empty() {
                href_trim.to_string()
            } else {
                "Liên kết chia sẻ".to_string()
            }
        }
    }
}

pub fn format_link_sidebar_preview(stored_content: &str, href: &str) -> String {
    let first = stored_content
        .split("\n──\n")
        .next()
        .unwrap_or(stored_content)
        .replace('\n', " ");
    let clean = first
        .trim()
        .strip_prefix("[Liên kết]")
        .unwrap_or(first.trim())
        .trim();
    let label = if !clean.is_empty() {
        clean.to_string()
    } else if let Some(host) = url::Url::parse(href.trim()).ok().and_then(|u| u.host_str().map(str::to_string)) {
        host
    } else {
        "Liên kết".to_string()
    };
    clamp_chars_ellipsis(&format!("🔗 {label}"), 80)
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn extract_meta_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let mut idx = 0usize;
    while let Some(rel) = lower[idx..].find(attr_name) {
        let start = idx + rel;
        let prev_ok = start == 0
            || lower.as_bytes()[start - 1].is_ascii_whitespace()
            || lower.as_bytes()[start - 1] == b'<';
        let after_idx = start + attr_name.len();
        if prev_ok && after_idx < tag.len() {
            let mut rest = tag[after_idx..].trim_start();
            if let Some(eq_rest) = rest.strip_prefix('=') {
                rest = eq_rest.trim_start();
                if let Some(quote) = rest.chars().next().filter(|&c| c == '"' || c == '\'') {
                    let inner = &rest[1..];
                    if let Some(end) = inner.find(quote) {
                        return Some(decode_html_entities(inner[..end].trim()));
                    }
                } else {
                    let end = rest
                        .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
                        .unwrap_or(rest.len());
                    if end > 0 {
                        return Some(decode_html_entities(rest[..end].trim()));
                    }
                }
            }
        }
        idx = after_idx;
    }
    None
}

fn parse_html_meta(html: &str, base_url: &url::Url) -> (String, String, String) {
    let mut og_title = String::new();
    let mut title_tag = String::new();
    let mut og_desc = String::new();
    let mut og_image = String::new();

    let lower = html.to_ascii_lowercase();
    if let Some(ts) = lower.find("<title") {
        if let Some(gt) = lower[ts..].find('>') {
            let content_start = ts + gt + 1;
            if let Some(end) = lower[content_start..].find("</title>") {
                title_tag = decode_html_entities(html[content_start..content_start + end].trim());
            }
        }
    }

    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &html[start..=start + end_rel];
        let key = extract_meta_attr(tag, "property")
            .or_else(|| extract_meta_attr(tag, "name"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if let Some(content) = extract_meta_attr(tag, "content").filter(|s| !s.is_empty()) {
            match key.as_str() {
                "og:title" | "twitter:title" if og_title.is_empty() => og_title = content,
                "og:description" | "twitter:description" | "description" if og_desc.is_empty() => {
                    og_desc = content
                }
                "og:image" | "twitter:image" | "og:image:secure_url" if og_image.is_empty() => {
                    if let Ok(resolved) = base_url.join(&content) {
                        let res_s = resolved.to_string();
                        if is_valid_image_url(&res_s, base_url.as_str()) {
                            og_image = res_s;
                        }
                    }
                }
                _ => {}
            }
        }
        pos = start + end_rel + 1;
    }

    let final_title = if !og_title.is_empty() {
        clamp_chars_ellipsis(&og_title, 200)
    } else {
        clamp_chars_ellipsis(&title_tag, 200)
    };
    let final_desc = clamp_chars_ellipsis(&og_desc, 320);
    (final_title, final_desc, og_image)
}

async fn fetch_link_preview_meta(raw_url: &str) -> (String, String, String, String) {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return (String::new(), String::new(), String::new(), String::new());
    };
    let host = parsed.host_str().unwrap_or("").to_string();
    if !matches!(parsed.scheme(), "https" | "http") {
        return (host, String::new(), String::new(), String::new());
    }

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(USER_AGENT),
    );
    let client = match apply_env_root_cert(
        reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3)),
    )
    .build()
    {
        Ok(c) => c,
        Err(_) => return (host, String::new(), String::new(), String::new()),
    };

    let Ok(resp) = client.get(parsed.clone()).send().await else {
        return (host, String::new(), String::new(), String::new());
    };
    if !resp.status().is_success() {
        return (host, String::new(), String::new(), String::new());
    }
    let is_html = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("html"));
    if !is_html {
        return (host, String::new(), String::new(), String::new());
    }
    let Ok(bytes) = resp.bytes().await else {
        return (host, String::new(), String::new(), String::new());
    };
    let cap = bytes.len().min(256 * 1024);
    let html = String::from_utf8_lossy(&bytes[..cap]);
    let (title, desc, thumb) = parse_html_meta(&html, &parsed);
    (host, title, desc, thumb)
}

pub fn format_duration_ms(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let total_secs = ((ms + 500) / 1000).max(1);
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

pub fn is_allowed_zalo_cookie_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if u.scheme() != "https" {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    ["zalo.me", "zalo.vn", "zaloapp.com", "zadn.vn", "zdn.vn", "zbox.vn"]
        .iter()
        .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
}

fn apply_env_root_cert(mut builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    if let Ok(cert_path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&cert_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    builder
}

/// Dedicated HTTP client for mobile CrossDB backup downloads, matching Electron `net.request`
/// defaults (no forced `Origin`/`Referer`, explicit cookie control, manual HTTPS redirects).
fn build_backup_download_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(USER_AGENT),
    );
    let builder = reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300));
    apply_env_root_cert(builder)
        .build()
        .expect("backup reqwest client build")
}

/// Merges session cookies from jar headers with explicit `zpw_sek`, deduplicated by name.
/// Returns `(cookie_header, ordered_cookie_names_only)`.
fn build_backup_cookie_header(jar_headers: &[Option<String>], zpw_sek: &str) -> (String, Vec<String>) {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut upsert = |name: &str, value: &str| {
        let key = name.trim();
        let val = value.trim();
        if key.is_empty() || val.is_empty() {
            return;
        }
        if let Some((_, existing)) = pairs.iter_mut().find(|(k, _)| k == key) {
            *existing = val.to_string();
        } else {
            pairs.push((key.to_string(), val.to_string()));
        }
    };

    for raw_opt in jar_headers {
        let Some(raw) = raw_opt.as_deref() else {
            continue;
        };
        for part in raw.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                upsert(k, v);
            }
        }
    }

    upsert("zpw_sek", zpw_sek);

    let names: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
    let header = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    (header, names)
}

fn is_sensitive_path_segment(seg: &str) -> bool {
    seg.len() > 24 || (seg.len() >= 16 && seg.bytes().any(|b| b.is_ascii_digit()))
}

/// Formats a URL for diagnostics with host, short masked path prefix, segment count, and
/// sorted query key names only (never values or long tokens).
fn safe_url_diag(u: &url::Url) -> String {
    let host = u.host_str().unwrap_or("<unknown>");
    let segments: Vec<&str> = u
        .path_segments()
        .map(|it| it.filter(|s| !s.is_empty()).collect())
        .unwrap_or_default();
    let prefix_parts: Vec<&str> = segments
        .iter()
        .take(2)
        .map(|s| {
            if is_sensitive_path_segment(s) {
                "<tok>"
            } else {
                *s
            }
        })
        .collect();
    let prefix = if prefix_parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", prefix_parts.join("/"))
    };
    let qkeys: BTreeSet<String> = u
        .query_pairs()
        .map(|(k, _)| k.into_owned())
        .filter(|k| !k.is_empty())
        .collect();
    let qkeys_str = qkeys.into_iter().collect::<Vec<_>>().join(",");
    format!(
        "host={host} path={prefix} segs={} qkeys=[{qkeys_str}]",
        segments.len()
    )
}

fn resolve_redirect_url(current: &url::Url, location: &str) -> Result<url::Url, String> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err("Location header rỗng khi chuyển hướng.".to_string());
    }
    let next = current
        .join(trimmed)
        .map_err(|e| format!("URL chuyển hướng không hợp lệ ({e})."))?;
    if next.scheme() != "https" {
        return Err("Từ chối chuyển hướng sang kết nối không phải HTTPS.".to_string());
    }
    Ok(next)
}

fn should_retry_backup_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::NOT_FOUND
            | reqwest::StatusCode::REQUEST_TIMEOUT
            | reqwest::StatusCode::TOO_MANY_REQUESTS
    ) || status.is_server_error()
}

fn format_safe_response_headers(headers: &reqwest::header::HeaderMap) -> String {
    let mut items = Vec::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "set-cookie" | "cookie" | "authorization" | "proxy-authenticate" | "www-authenticate"
        ) {
            continue;
        }
        let keep = matches!(
            lower.as_str(),
            "server" | "content-type" | "content-length" | "location" | "cf-ray" | "via"
        ) || lower.starts_with("x-");
        if !keep {
            continue;
        }
        let Ok(raw_val) = value.to_str() else {
            continue;
        };
        let sanitized = if lower == "location" {
            if let Ok(u) = url::Url::parse(raw_val.trim()) {
                safe_url_diag(&u)
            } else {
                "<relative>".to_string()
            }
        } else {
            raw_val
                .chars()
                .filter(|&c| c != '\r' && c != '\n')
                .take(80)
                .collect()
        };
        items.push(format!("{lower}={sanitized}"));
    }
    let joined = items.join("; ");
    joined.chars().take(240).collect()
}

pub fn format_file_size(bytes: u64) -> String {
    if bytes == 0 {
        return String::new();
    }
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub struct WorkerHandle {
    pub tx: mpsc::UnboundedSender<UiCommand>,
}

pub fn spawn_worker(
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint_fn: Arc<dyn Fn() + Send + Sync>,
) -> WorkerHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("Tokio runtime init failed");
        rt.block_on(worker_main(cmd_rx, event_tx, repaint_fn));
    });
    WorkerHandle { tx: cmd_tx }
}

struct ActiveMobileSync {
    keypair: Arc<RsaSyncKeyPair>,
    pc_name: String,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone)]
struct SyncMsgInfo {
    raw_uid: String,
    url: String,
    checksum: String,
    public_key: String,
    encrypted_key: String,
    db_format: i64,
    msg_thread: i64,
    msg_total: i64,
    data_keys: Vec<String>,
}

#[derive(Default)]
struct AsyncFileWaiterState {
    completed: HashMap<String, String>,
    completed_order: VecDeque<String>,
    waiters: HashMap<String, Vec<oneshot::Sender<String>>>,
}

#[derive(Default)]
struct AsyncFileWaiterHub {
    inner: Mutex<AsyncFileWaiterState>,
}

impl AsyncFileWaiterHub {
    fn complete(&self, file_id: &str, url: &str) {
        let fid = file_id.trim();
        let url_clean = url.trim();
        if fid.is_empty() || url_clean.is_empty() {
            return;
        }
        let waiters = {
            let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if !st.completed.contains_key(fid) {
                st.completed_order.push_back(fid.to_string());
            }
            st.completed.insert(fid.to_string(), url_clean.to_string());
            while st.completed_order.len() > 256 {
                if let Some(old) = st.completed_order.pop_front() {
                    st.completed.remove(&old);
                }
            }
            st.waiters.remove(fid).unwrap_or_default()
        };
        for tx in waiters {
            let _ = tx.send(url_clean.to_string());
        }
    }

    fn subscribe(&self, file_id: &str) -> Result<String, oneshot::Receiver<String>> {
        let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(url) = st.completed.get(file_id) {
            return Ok(url.clone());
        }
        let (tx, rx) = oneshot::channel();
        st.waiters.entry(file_id.to_string()).or_default().push(tx);
        Err(rx)
    }

    fn cleanup_closed_waiters(&self, file_id: &str) {
        let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(list) = st.waiters.get_mut(file_id) {
            list.retain(|tx| !tx.is_closed());
            if list.is_empty() {
                st.waiters.remove(file_id);
            }
        }
    }
}

#[derive(Clone)]
struct WorkerDeps {
    http: reqwest::Client,
    public_http: reqwest::Client,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    img_sem: Arc<Semaphore>,
    img_inflight: Arc<Mutex<HashSet<String>>>,
    async_files: Arc<AsyncFileWaiterHub>,
}

impl WorkerDeps {
    fn emit(&self, ev: AppEvent) {
        let _ = self.event_tx.send(ev);
        (self.repaint)();
    }

    fn log(&self, line: impl AsRef<str>) {
        emit_log(&self.event_tx, &self.repaint, line);
    }
}

struct WorkerCtx {
    http: reqwest::Client,
    public_http: reqwest::Client,
    cookie_jar: Arc<reqwest::cookie::Jar>,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    imei: String,
    session: Option<SessionInfo>,
    qr_cancel: Option<oneshot::Sender<()>>,
    ws_cancel: Option<oneshot::Sender<()>>,
    ws_repull_tx: Option<mpsc::UnboundedSender<WsControlCmd>>,
    img_sem: Arc<Semaphore>,
    img_inflight: Arc<Mutex<HashSet<String>>>,
    sticker_cache: HashMap<i64, StickerItem>,
    mobile_sync: Option<ActiveMobileSync>,
    last_auto_transfer_ts: i64,
    hist_cooldown: HashMap<String, std::time::Instant>,
    async_files: Arc<AsyncFileWaiterHub>,
    active_conv_id: Arc<Mutex<Option<String>>>,
}

enum WsControlCmd {
    Repull,
    FullResync,
}

impl WorkerCtx {
    fn deps(&self) -> WorkerDeps {
        WorkerDeps {
            http: self.http.clone(),
            public_http: self.public_http.clone(),
            storage: self.storage.clone(),
            event_tx: self.event_tx.clone(),
            repaint: self.repaint.clone(),
            img_sem: self.img_sem.clone(),
            img_inflight: self.img_inflight.clone(),
            async_files: self.async_files.clone(),
        }
    }

    fn emit(&self, ev: AppEvent) {
        let _ = self.event_tx.send(ev);
        (self.repaint)();
    }

    fn log(&self, line: impl AsRef<str>) {
        emit_log(&self.event_tx, &self.repaint, line);
    }

    fn cancel_qr(&mut self) {
        if let Some(tx) = self.qr_cancel.take() {
            let _ = tx.send(());
        }
    }

    fn cancel_ws(&mut self) {
        if let Some(tx) = self.ws_cancel.take() {
            let _ = tx.send(());
        }
        self.ws_repull_tx = None;
    }
}

async fn worker_main(
    mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
) {
    let storage = match Storage::open_default() {
        Ok(s) => s,
        Err(e) => {
            let _ = event_tx.send(AppEvent::AuthPhaseChanged(AuthPhase::Error(e)));
            return;
        }
    };

    let imei = if let Some(existing) = storage.get_kv("imei") {
        existing
    } else {
        let fresh = uuid::Uuid::new_v4().to_string();
        let _ = storage.set_kv("imei", &fresh);
        fresh
    };

    let saved_sek = storage.get_kv("zpw_sek").filter(|s| !s.is_empty());
    let cached_convs = storage.load_conversations().unwrap_or_default();

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(USER_AGENT),
    );
    headers.insert(
        reqwest::header::ORIGIN,
        reqwest::header::HeaderValue::from_static("https://chat.zalo.me"),
    );
    headers.insert(
        reqwest::header::REFERER,
        reqwest::header::HeaderValue::from_static("https://chat.zalo.me/"),
    );

    let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
    let client_builder = reqwest::Client::builder()
        .default_headers(headers)
        .cookie_provider(cookie_jar.clone())
        .timeout(Duration::from_secs(60));
    let http = apply_env_root_cert(client_builder)
        .build()
        .expect("reqwest client build");

    let mut pub_headers = reqwest::header::HeaderMap::new();
    pub_headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(
            "LVZ/0.7.0 (Native Windows Desktop Client; +https://github.com/xomno01/LVZ)",
        ),
    );
    let public_http = apply_env_root_cert(
        reqwest::Client::builder()
            .default_headers(pub_headers)
            .timeout(Duration::from_secs(15)),
    )
    .build()
    .expect("public reqwest client build");

    let _ = std::fs::write(log_file_path(), "");

    let mut ctx = WorkerCtx {
        http,
        public_http,
        cookie_jar,
        storage: Arc::new(Mutex::new(storage)),
        event_tx,
        repaint,
        imei: imei.clone(),
        session: None,
        qr_cancel: None,
        ws_cancel: None,
        ws_repull_tx: None,
        img_sem: Arc::new(Semaphore::new(6)),
        img_inflight: Arc::new(Mutex::new(HashSet::new())),
        sticker_cache: HashMap::new(),
        mobile_sync: None,
        last_auto_transfer_ts: 0,
        hist_cooldown: HashMap::new(),
        async_files: Arc::new(AsyncFileWaiterHub::default()),
        active_conv_id: Arc::new(Mutex::new(None)),
    };

    ctx.log(format!("[BOOT] LVZ initialized (imei={})", ctx.imei));

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalMsg>();

    if let Some(sek) = saved_sek {
        ctx.log("[AUTH] Found saved zpw_sek session, attempting getLoginInfo...");
        ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Initializing));
        match fetch_login_info(&ctx.http, &ctx.imei, &sek).await {
            Ok(mut session) => {
                if let Ok(st) = ctx.storage.lock() {
                    if let Some(saved_name) = st.get_kv("display_name").filter(|s| !s.is_empty()) {
                        if session.display_name == session.uid || session.display_name.is_empty() {
                            session.display_name = saved_name;
                        }
                    }
                    if let Some(saved_avt) = st.get_kv("self_avatar_url").filter(|s| !s.is_empty()) {
                        session.self_avatar_url = saved_avt;
                    }
                }
                if !cached_convs.is_empty() {
                    ctx.emit(AppEvent::ConversationsLoaded(cached_convs));
                }
                activate_session(&mut ctx, session, &internal_tx).await;
            }
            Err(e) => {
                ctx.log(format!(
                    "[AUTH] Saved session expired/invalid ({e}), requesting fresh QR"
                ));
                if let Ok(st) = ctx.storage.lock() {
                    let _ = st.remove_kv("zpw_sek");
                }
                start_qr_flow(&mut ctx, &internal_tx).await;
            }
        }
    } else {
        start_qr_flow(&mut ctx, &internal_tx).await;
    }

    loop {
        tokio::select! {
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    UiCommand::RefreshQr => {
                        start_qr_flow(&mut ctx, &internal_tx).await;
                    }
                    UiCommand::RetrySessionLogin => {}
                    UiCommand::RefreshConversations => {
                        if let Some(sess) = ctx.session.clone() {
                            sync_all_data(&mut ctx, &sess, &internal_tx, false).await;
                            if let Some(tx) = &ctx.ws_repull_tx {
                                let _ = tx.send(WsControlCmd::Repull);
                            }
                        }
                    }
                    UiCommand::FullResync => {
                        if let Some(sess) = ctx.session.clone() {
                            if let Ok(st) = ctx.storage.lock() {
                                let _ = st.reset_all_queue_cursors();
                            }
                            ctx.log("[SYNC] Starting full deep sync (cursors reset, all queues + mediastore + read states)...");
                            sync_all_data(&mut ctx, &sess, &internal_tx, true).await;
                            if let Some(tx) = &ctx.ws_repull_tx {
                                let _ = tx.send(WsControlCmd::FullResync);
                            }
                        }
                    }
                    UiCommand::SyncFromMobile => {
                        if let Some(sess) = ctx.session.clone() {
                            start_mobile_sync(&mut ctx, &sess, String::new(), false).await;
                        }
                    }
                    UiCommand::CancelMobileSync => {
                        if let Some(sess) = ctx.session.clone() {
                            cancel_mobile_sync(&mut ctx, &sess).await;
                        }
                    }
                    UiCommand::LoadOlderHistory { conv_id, peer_id, is_group, oldest_msg_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            let http = ctx.http.clone();
                            let storage = ctx.storage.clone();
                            let event_tx = ctx.event_tx.clone();
                            let repaint = ctx.repaint.clone();
                            let ws_repull = ctx.ws_repull_tx.clone();
                            let is_send2me = !sess.send2me_id.is_empty() && peer_id == sess.send2me_id;
                            tokio::spawn(async move {
                                handle_load_older_history(
                                    http,
                                    sess,
                                    storage,
                                    event_tx,
                                    repaint,
                                    ws_repull,
                                    conv_id,
                                    peer_id,
                                    is_group,
                                    is_send2me,
                                    oldest_msg_id,
                                )
                                .await;
                            });
                        }
                    }
                    UiCommand::LoadConversationHistory { conv_id, peer_id, is_group } => {
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = Some(conv_id.clone());
                        }
                        if let Ok(st) = ctx.storage.lock() {
                            let _ = st.clear_unread(&conv_id);
                            if let Some(updated_conv) = st.get_conversation(&conv_id) {
                                ctx.emit(AppEvent::ConversationUpdated(updated_conv));
                            }
                            if let Ok(msgs) = st.load_messages(&conv_id, 500) {
                                let mut to_resolve = Vec::new();
                                for m in &msgs {
                                    if m.msg_type == "chat.sticker" && !m.thumb_url.contains("#frames=") {
                                        if let Some(sid) = extract_sticker_id_from_url(&m.thumb_url) {
                                            to_resolve.push((m.conv_id.clone(), m.msg_id.clone(), sid));
                                        }
                                    }
                                }
                                if !to_resolve.is_empty() {
                                    let _ = internal_tx.send(InternalMsg::StickersDiscovered(to_resolve));
                                }
                                ctx.emit(AppEvent::MessagesLoaded { conv_id: conv_id.clone(), messages: msgs });
                            }
                        }
                        if let Some(sess) = ctx.session.clone() {
                            let is_oa = !is_group && !sess.send2me_id.is_empty() && peer_id == sess.send2me_id;
                            let cooldown_ok = ctx
                                .hist_cooldown
                                .get(&conv_id)
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
                            if (is_group || is_oa) && cooldown_ok {
                                ctx.hist_cooldown.insert(conv_id.clone(), std::time::Instant::now());
                                let http = ctx.http.clone();
                                let storage = ctx.storage.clone();
                                let event_tx = ctx.event_tx.clone();
                                let repaint = ctx.repaint.clone();
                                tokio::spawn(async move {
                                    let mut fetched = Vec::new();
                                    if let Ok(cloud) = fetch_cloud_history(&http, &sess, &conv_id, &peer_id, is_group, is_oa, None).await {
                                        fetched.extend(cloud);
                                    }
                                    if is_group {
                                        if let Ok(ms) = fetch_group_mediastore_preview(&http, &sess, &conv_id, &peer_id).await {
                                            fetched.extend(ms);
                                        }
                                    }
                                    if !fetched.is_empty() {
                                        if let Ok(mut st) = storage.lock() {
                                            let _ = st.insert_messages_batch(&fetched);
                                            st.backfill_missing_sender_names();
                                            st.reconcile_conversation_timestamps();
                                            st.reconcile_unread_counts();
                                            if let Ok(merged) = st.load_messages(&conv_id, 500) {
                                                let _ = event_tx.send(AppEvent::MessagesLoaded { conv_id: conv_id.clone(), messages: merged });
                                            }
                                            if let Ok(convs) = st.load_conversations() {
                                                let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
                                            }
                                            (repaint)();
                                        }
                                        emit_log(&event_tx, &repaint, format!("[SYNC] History loaded {} items for {}", fetched.len(), conv_id));
                                    }
                                });
                            }
                        }
                    }
                    UiCommand::FetchImage { url, is_avatar } => {
                        spawn_image_fetch(&ctx.deps(), url, is_avatar);
                    }
                    UiCommand::FetchFullImage { url } => {
                        spawn_full_image_fetch(&ctx.deps(), url);
                    }
                    UiCommand::SendMessage { conv_id, peer_id, is_group, text } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_message(deps, sess, conv_id, peer_id, is_group, text).await;
                            });
                        }
                    }
                    UiCommand::SendPhotoBytes { conv_id, peer_id, is_group, filename, bytes, width, height, caption } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_photo(deps, sess, conv_id, peer_id, is_group, filename, bytes, width, height, caption).await;
                            });
                        }
                    }
                    UiCommand::SendFilePath { conv_id, peer_id, is_group, path } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_file(deps, sess, conv_id, peer_id, is_group, path).await;
                            });
                        }
                    }
                    UiCommand::LoadStickerPack { cate_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_load_sticker_pack(&mut ctx, &sess, cate_id).await;
                        }
                    }
                    UiCommand::SendSticker { conv_id, peer_id, is_group, sticker_id, cate_id, stype, preview_url } => {
                        if let Some(sess) = ctx.session.clone() {
                            let thumb_override = ctx.sticker_cache.get(&sticker_id).map(sticker_display_url);
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_sticker(deps, sess, conv_id, peer_id, is_group, sticker_id, cate_id, stype, preview_url, thumb_override).await;
                            });
                        }
                    }
                    UiCommand::SendQuote { conv_id, peer_id, is_group, text, target } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_quote(deps, sess, conv_id, peer_id, is_group, text, *target).await;
                            });
                        }
                    }
                    UiCommand::SendReaction { conv_id, peer_id, is_group, msg_id, cli_msg_id, msg_type, r_icon, r_type } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_reaction(deps, sess, conv_id, peer_id, is_group, msg_id, cli_msg_id, msg_type, r_icon, r_type).await;
                            });
                        }
                    }
                    UiCommand::UndoMessage { conv_id, peer_id, is_group, msg_id, cli_msg_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_undo_message(deps, sess, conv_id, peer_id, is_group, msg_id, cli_msg_id).await;
                            });
                        }
                    }
                    UiCommand::SendTyping { peer_id, is_group } => {
                        if let Some(sess) = ctx.session.clone() {
                            let http = ctx.http.clone();
                            tokio::spawn(async move {
                                let _ = send_typing_req(&http, &sess, &peer_id, is_group).await;
                            });
                        }
                    }
                    UiCommand::SendSeen { conv_id, peer_id, is_group, msg_id, cli_msg_id, sender_id, msg_type } => {
                        if let Ok(st) = ctx.storage.lock() {
                            st.update_last_seen_msg_id(&conv_id, &msg_id);
                            let _ = st.clear_unread(&conv_id);
                        }
                        if let Some(sess) = ctx.session.clone() {
                            let http = ctx.http.clone();
                            tokio::spawn(async move {
                                let _ = send_seen_req(&http, &sess, &peer_id, is_group, &msg_id, &cli_msg_id, &sender_id, &msg_type).await;
                            });
                        }
                    }
                    UiCommand::MarkRead { conv_id } => {
                        if let Ok(st) = ctx.storage.lock() {
                            let _ = st.clear_unread(&conv_id);
                            if let Some(updated_conv) = st.get_conversation(&conv_id) {
                                ctx.emit(AppEvent::ConversationUpdated(updated_conv));
                            }
                        }
                    }
                    UiCommand::SearchInConversation {
                        req_id,
                        conv_id,
                        query,
                        media_filter,
                    } => {
                        let storage = ctx.storage.clone();
                        let event_tx = ctx.event_tx.clone();
                        let repaint = ctx.repaint.clone();
                        tokio::task::spawn_blocking(move || {
                            let hits = if let Ok(st) = storage.lock() {
                                st.search_messages_in_conv(&conv_id, &query, media_filter, 200)
                                    .unwrap_or_default()
                            } else {
                                Vec::new()
                            };
                            let _ = event_tx.send(AppEvent::InChatSearchResults {
                                req_id,
                                conv_id,
                                query,
                                hits,
                            });
                            (repaint)();
                        });
                    }
                    UiCommand::SearchGlobal {
                        req_id,
                        query,
                        scope,
                    } => {
                        let storage = ctx.storage.clone();
                        let event_tx = ctx.event_tx.clone();
                        let repaint = ctx.repaint.clone();
                        tokio::task::spawn_blocking(move || {
                            let (convs, hits) = if let Ok(st) = storage.lock() {
                                st.search_global(&query, scope, 120).unwrap_or_default()
                            } else {
                                (Vec::new(), Vec::new())
                            };
                            let _ = event_tx.send(AppEvent::GlobalSearchResults {
                                req_id,
                                query,
                                convs,
                                hits,
                            });
                            (repaint)();
                        });
                    }
                    UiCommand::LoadMessagesAround {
                        req_id,
                        conv_id,
                        target_msg_id,
                        target_ts,
                    } => {
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = Some(conv_id.clone());
                        }
                        let storage = ctx.storage.clone();
                        let event_tx = ctx.event_tx.clone();
                        let repaint = ctx.repaint.clone();
                        let itx = internal_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Ok(st) = storage.lock() {
                                if let Ok(msgs) = st.load_messages_around(&conv_id, &target_msg_id, target_ts, 150) {
                                    let mut to_resolve = Vec::new();
                                    for m in &msgs {
                                        if m.msg_type == "chat.sticker" && !m.thumb_url.contains("#frames=") {
                                            if let Some(sid) = extract_sticker_id_from_url(&m.thumb_url) {
                                                to_resolve.push((m.conv_id.clone(), m.msg_id.clone(), sid));
                                            }
                                        }
                                    }
                                    if !to_resolve.is_empty() {
                                        let _ = itx.send(InternalMsg::StickersDiscovered(to_resolve));
                                    }
                                    let _ = event_tx.send(AppEvent::MessagesLoadedAround {
                                        req_id,
                                        conv_id,
                                        messages: msgs,
                                        target_msg_id,
                                    });
                                    (repaint)();
                                }
                            }
                        });
                    }
                    UiCommand::LoadLatestMessages { conv_id } => {
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = Some(conv_id.clone());
                        }
                        let storage = ctx.storage.clone();
                        let event_tx = ctx.event_tx.clone();
                        let repaint = ctx.repaint.clone();
                        let itx = internal_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            if let Ok(st) = storage.lock() {
                                if let Ok(msgs) = st.load_messages(&conv_id, 500) {
                                    let mut to_resolve = Vec::new();
                                    for m in &msgs {
                                        if m.msg_type == "chat.sticker" && !m.thumb_url.contains("#frames=") {
                                            if let Some(sid) = extract_sticker_id_from_url(&m.thumb_url) {
                                                to_resolve.push((m.conv_id.clone(), m.msg_id.clone(), sid));
                                            }
                                        }
                                    }
                                    if !to_resolve.is_empty() {
                                        let _ = itx.send(InternalMsg::StickersDiscovered(to_resolve));
                                    }
                                    let _ = event_tx.send(AppEvent::MessagesLoaded {
                                        conv_id,
                                        messages: msgs,
                                    });
                                    (repaint)();
                                }
                            }
                        });
                    }
                    UiCommand::LoadConversationMedia { conv_id, peer_id, is_group, kind, fetch_remote } => {
                        let deps = ctx.deps();
                        let sess = ctx.session.clone();
                        tokio::spawn(async move {
                            handle_load_conversation_media(deps, sess, conv_id, peer_id, is_group, kind, fetch_remote).await;
                        });
                    }
                    UiCommand::LoadGroupMembers { conv_id, peer_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_load_group_members(deps, sess, conv_id, peer_id).await;
                            });
                        }
                    }
                    UiCommand::TogglePinConversation { conv_id, peer_id, is_group, pin } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_toggle_pin_conversation(deps, sess, conv_id, peer_id, is_group, pin).await;
                            });
                        }
                    }
                    UiCommand::ToggleMarkUnread { conv_id, peer_id, is_group, mark_unread } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_toggle_mark_unread(deps, sess, conv_id, peer_id, is_group, mark_unread).await;
                            });
                        }
                    }
                    UiCommand::DeleteMessageOnlyMe { conv_id, peer_id, is_group, msg } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_delete_message_only_me(deps, sess, conv_id, peer_id, is_group, *msg).await;
                            });
                        }
                    }
                    UiCommand::ForwardMessage { target_conv_id, target_peer_id, target_is_group, msg } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_forward_message(deps, sess, target_conv_id, target_peer_id, target_is_group, *msg).await;
                            });
                        }
                    }
                    UiCommand::LookupUserByPhone { phone } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_lookup_user_by_phone(deps, sess, phone).await;
                            });
                        } else {
                            ctx.emit(AppEvent::PhoneLookupResult {
                                phone,
                                result: Err("Cần đăng nhập để tra cứu số điện thoại.".to_string()),
                            });
                        }
                    }
                    UiCommand::OpenDirectChatWithUser { uid, display_name, avatar_url } => {
                        if let Ok(st) = ctx.storage.lock() {
                            match st.ensure_direct_conversation(&uid, &display_name, &avatar_url) {
                                Ok(conv) => {
                                    let cid = conv.id.clone();
                                    if let Ok(mut active) = ctx.active_conv_id.lock() {
                                        *active = Some(cid.clone());
                                    }
                                    let msgs = st.load_messages(&cid, 500).unwrap_or_default();
                                    if let Ok(convs) = st.load_conversations() {
                                        ctx.emit(AppEvent::ConversationsLoaded(convs));
                                    }
                                    ctx.emit(AppEvent::MessagesLoaded {
                                        conv_id: cid,
                                        messages: msgs,
                                    });
                                }
                                Err(e) => {
                                    ctx.emit(AppEvent::ToastNotice {
                                        message: format!("Không mở được hội thoại: {e}"),
                                        is_error: true,
                                    });
                                }
                            }
                        }
                        if !avatar_url.is_empty() {
                            spawn_image_fetch(&ctx.deps(), avatar_url, true);
                        }
                    }
                    UiCommand::SearchMapPlaces { req_id, query } => {
                        let deps = ctx.deps();
                        tokio::spawn(async move {
                            handle_search_map_places(deps, req_id, query).await;
                        });
                    }
                    UiCommand::SendLocation { conv_id, peer_id, is_group, lat, lon, label } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_send_location(deps, sess, conv_id, peer_id, is_group, lat, lon, label).await;
                            });
                        }
                    }
                    UiCommand::Logout => {
                        ctx.cancel_qr();
                        ctx.cancel_ws();
                        ctx.session = None;
                        ctx.mobile_sync = None;
                        ctx.hist_cooldown.clear();
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = None;
                        }
                        if let Ok(mut st) = ctx.storage.lock() {
                            let _ = st.clear_account_data();
                        }
                        ctx.emit(AppEvent::WsStatusChanged(WsStatus::Disconnected));
                        ctx.emit(AppEvent::MobileSyncProgress {
                            active: false,
                            message: String::new(),
                        });
                        ctx.emit(AppEvent::LoggedOut);
                        start_qr_flow(&mut ctx, &internal_tx).await;
                    }
                }
            }
            Some(imsg) = internal_rx.recv() => {
                match imsg {
                    InternalMsg::QrConfirmed { zpw_sek, .. } => {
                        ctx.log("[QR] Confirmed on mobile, calling getLoginInfo...");
                        match fetch_login_info(&ctx.http, &ctx.imei, &zpw_sek).await {
                            Ok(session) => {
                                activate_session(&mut ctx, session, &internal_tx).await;
                            }
                            Err(e) => {
                                ctx.log(format!("[AUTH] getLoginInfo failed: {e}"));
                                ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Error(e)));
                            }
                        }
                    }
                    InternalMsg::QrFailed(reason) => {
                        ctx.log(format!("[QR] Flow stopped: {reason}"));
                        ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Expired(reason)));
                    }
                    InternalMsg::UnknownUidsDiscovered(uids) => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                resolve_unknown_profiles(&deps, &sess, uids).await;
                            });
                        }
                    }
                    InternalMsg::UnknownGroupsDiscovered(gids) => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                resolve_unknown_groups(&deps, &sess, gids).await;
                            });
                        }
                    }
                    InternalMsg::StickersDiscovered(stickers) => {
                        if let Some(sess) = ctx.session.clone() {
                            resolve_stickers_detail(&mut ctx, &sess, stickers).await;
                        }
                    }
                    InternalMsg::RefreshPinsAndUnreads => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                refresh_pins_and_unreads(&deps, &sess).await;
                            });
                        }
                    }
                    InternalMsg::TransferAfterLoginReceived { temp_key, imei, ts } => {
                        if let Some(sess) = ctx.session.clone() {
                            let imei_ok = imei.is_empty() || imei == sess.imei;
                            let total_msgs = ctx
                                .storage
                                .lock()
                                .ok()
                                .map(|st| st.total_message_count())
                                .unwrap_or(0);
                            let now = now_ms();
                            let age_ok = ts <= 0 || (now - normalize_ts_ms(ts)).abs() < 600_000;
                            if imei_ok
                                && age_ok
                                && !temp_key.is_empty()
                                && ctx.mobile_sync.is_none()
                                && total_msgs < 10
                                && now - ctx.last_auto_transfer_ts > 60_000
                            {
                                ctx.last_auto_transfer_ts = now;
                                ctx.log("[MOBILE-SYNC] Auto-starting transfer_after_login pull_mobile_msg...");
                                start_mobile_sync(&mut ctx, &sess, temp_key, true).await;
                            }
                        }
                    }
                    InternalMsg::MobileSyncUserConfirm {
                        pc_name,
                        public_key,
                        user_action,
                    } => {
                        let matches = ctx.mobile_sync.as_ref().is_some_and(|a| {
                            a.keypair.public_key_spki_b64 == public_key
                                && (pc_name.is_empty() || a.pc_name == pc_name)
                        });
                        if matches {
                            match user_action {
                                1 | 3 => {
                                    ctx.log("[MOBILE-SYNC] User confirmed transfer on phone");
                                    ctx.emit(AppEvent::MobileSyncProgress {
                                        active: true,
                                        message: "Điện thoại đã xác nhận! Đang chuẩn bị dữ liệu lịch sử...".to_string(),
                                    });
                                }
                                0 => {
                                    ctx.log("[MOBILE-SYNC] User rejected transfer on phone");
                                    ctx.mobile_sync = None;
                                    ctx.emit(AppEvent::MobileSyncProgress {
                                        active: false,
                                        message: "Bạn đã từ chối yêu cầu đồng bộ trên điện thoại.".to_string(),
                                    });
                                }
                                2 => {
                                    ctx.log("[MOBILE-SYNC] Phone busy restoring");
                                    ctx.mobile_sync = None;
                                    ctx.emit(AppEvent::MobileSyncProgress {
                                        active: false,
                                        message: "Điện thoại đang bận khôi phục dữ liệu, vui lòng thử lại sau.".to_string(),
                                    });
                                }
                                other => {
                                    ctx.log(format!("[MOBILE-SYNC] user_confirm action={other}"));
                                }
                            }
                        }
                    }
                    InternalMsg::MobileSyncTransferError {
                        pc_name,
                        public_key,
                        status,
                        error_code,
                    } => {
                        let matches = ctx.mobile_sync.as_ref().is_some_and(|a| {
                            a.keypair.public_key_spki_b64 == public_key
                                && (pc_name.is_empty() || a.pc_name == pc_name)
                        });
                        if matches {
                            if error_code != 0 {
                                ctx.log(format!("[MOBILE-SYNC] transfer_error error_code={error_code}"));
                                ctx.mobile_sync = None;
                                ctx.emit(AppEvent::MobileSyncProgress {
                                    active: false,
                                    message: format!("Đồng bộ từ điện thoại thất bại (mã lỗi {error_code})."),
                                });
                            } else if status == 1 {
                                ctx.emit(AppEvent::MobileSyncProgress {
                                    active: true,
                                    message: "Điện thoại đang đóng gói & tải lên lịch sử tin nhắn...".to_string(),
                                });
                            } else if status == 2 {
                                ctx.emit(AppEvent::MobileSyncProgress {
                                    active: true,
                                    message: "Điện thoại đang chờ — hãy mở ứng dụng Zalo trên điện thoại.".to_string(),
                                });
                            }
                        }
                    }
                    InternalMsg::MobileSyncBackupReady(info) => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_mobile_sync_backup_ready(&ctx, &sess, &internal_tx, info);
                        }
                    }
                    InternalMsg::MobileSyncFinished(pk) => {
                        if ctx
                            .mobile_sync
                            .as_ref()
                            .is_some_and(|a| a.keypair.public_key_spki_b64 == pk)
                        {
                            ctx.mobile_sync = None;
                        }
                    }
                }
            }
            else => break,
        }
    }
}

enum InternalMsg {
    QrConfirmed {
        zpw_sek: String,
        #[allow(dead_code)]
        uid: String,
        #[allow(dead_code)]
        display_name: String,
    },
    QrFailed(String),
    UnknownUidsDiscovered(Vec<String>),
    UnknownGroupsDiscovered(Vec<String>),
    StickersDiscovered(Vec<(String, String, i64)>),
    RefreshPinsAndUnreads,
    TransferAfterLoginReceived {
        temp_key: String,
        imei: String,
        ts: i64,
    },
    MobileSyncUserConfirm {
        pc_name: String,
        public_key: String,
        user_action: i64,
    },
    MobileSyncTransferError {
        pc_name: String,
        public_key: String,
        status: i64,
        error_code: i64,
    },
    MobileSyncBackupReady(SyncMsgInfo),
    MobileSyncFinished(String),
}

fn spawn_image_fetch(deps: &WorkerDeps, url: String, is_avatar: bool) {
    let clean = url.trim().to_string();
    let (http_url, _, _) = parse_sprite_meta(&clean);
    if http_url.is_empty() || (!http_url.starts_with("http://") && !http_url.starts_with("https://")) {
        return;
    }
    let key = format!("{}:{}", if is_avatar { "avt" } else { "med" }, clean);
    {
        let Ok(mut set) = deps.img_inflight.lock() else { return };
        if !set.insert(key.clone()) {
            return;
        }
    }

    let client = if clean.starts_with("https://tile.openstreetmap.org/") {
        deps.public_http.clone()
    } else {
        deps.http.clone()
    };
    let sem = deps.img_sem.clone();
    let event_tx = deps.event_tx.clone();
    let repaint = deps.repaint.clone();
    let inflight = deps.img_inflight.clone();

    tokio::spawn(async move {
        let _permit = sem.acquire_owned().await;
        match load_or_fetch_image(&client, &clean, is_avatar).await {
            Ok((w, h, rgba)) => {
                let _ = event_tx.send(AppEvent::ImageReady {
                    url: clean.clone(),
                    width: w,
                    height: h,
                    rgba,
                    is_avatar,
                });
                (repaint)();
            }
            Err(err) => {
                emit_log(&event_tx, &repaint, format!("[IMG] Failed {clean}: {err}"));
                let _ = event_tx.send(AppEvent::ImageFailed {
                    url: clean.clone(),
                    reason: err,
                });
                (repaint)();
            }
        }
        if let Ok(mut set) = inflight.lock() {
            set.remove(&key);
        }
    });
}

pub fn is_jxl_url(u: &str) -> bool {
    let path = u.split(['?', '#']).next().unwrap_or(u);
    path.to_ascii_lowercase().ends_with(".jxl")
}

fn replace_jxl_segment(stem: &str, replacement: &str) -> Option<String> {
    let lower = stem.to_ascii_lowercase();
    let idx = lower.find("/jxl/")?;
    let mut out = String::with_capacity(stem.len() + replacement.len());
    out.push_str(&stem[..idx]);
    out.push_str(replacement);
    out.push_str(&stem[idx + 5..]);
    Some(out)
}

fn jxl_fallback_candidates(u: &str) -> Vec<String> {
    let (base, rest) = match u.find(['?', '#']) {
        Some(idx) => (&u[..idx], &u[idx..]),
        None => (u, ""),
    };
    if !base.to_ascii_lowercase().ends_with(".jxl") {
        return Vec::new();
    }
    let stem = &base[..base.len() - 4];
    let mut cands = Vec::with_capacity(2);
    if let Some(jpg_seg) = replace_jxl_segment(stem, "/jpg/") {
        cands.push(format!("{jpg_seg}.jpg{rest}"));
        if let Some(slash_seg) = replace_jxl_segment(stem, "/") {
            cands.push(format!("{slash_seg}.jpg{rest}"));
        }
    } else {
        cands.push(format!("{stem}.jpg{rest}"));
    }
    cands
}

fn jpg_to_jxl_fallback(u: &str) -> Option<String> {
    let (base, rest) = match u.find(['?', '#']) {
        Some(idx) => (&u[..idx], &u[idx..]),
        None => (u, ""),
    };
    let lower = base.to_ascii_lowercase();
    let stem = if lower.ends_with(".jpeg") {
        &base[..base.len() - 5]
    } else if lower.ends_with(".jpg") {
        &base[..base.len() - 4]
    } else {
        return None;
    };
    let lower_stem = stem.to_ascii_lowercase();
    let idx = lower_stem.find("/jpg/")?;
    let mut out = String::with_capacity(base.len() + rest.len());
    out.push_str(&stem[..idx]);
    out.push_str("/jxl/");
    out.push_str(&stem[idx + 5..]);
    out.push_str(".jxl");
    out.push_str(rest);
    Some(out)
}

fn image_fetch_candidates(url: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(4);
    let mut push_unique = |cand: String| {
        if !cand.is_empty() && !out.iter().any(|existing| existing == &cand) {
            out.push(cand);
        }
    };
    if is_jxl_url(url) {
        let mut jxl_cands = jxl_fallback_candidates(url).into_iter();
        if let Some(first_jpg) = jxl_cands.next() {
            push_unique(first_jpg);
        }
        push_unique(url.to_string());
        for cand in jxl_cands {
            push_unique(cand);
        }
    } else {
        push_unique(url.to_string());
        if let Some(jxl_u) = jpg_to_jxl_fallback(url) {
            push_unique(jxl_u);
        }
    }
    out
}

fn is_jxl_bytes(bytes: &[u8]) -> bool {
    const JXL_CONTAINER_SIG: &[u8; 12] = b"\x00\x00\x00\x0CJXL \r\n\x87\n";
    (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x0A)
        || (bytes.len() >= 12 && &bytes[..12] == JXL_CONTAINER_SIG)
}

fn decode_jxl_bytes(bytes: &[u8]) -> Result<DynamicImage, String> {
    let decoder = JxlDecoder::new(Cursor::new(bytes))
        .map_err(|e| format!("jxl init err: {e}"))?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > 64_000_000 {
        return Err(format!("jxl dimensions out of bounds: {w}x{h}"));
    }
    DynamicImage::from_decoder(decoder).map_err(|e| format!("jxl decode err: {e}"))
}

fn decode_image_bytes(bytes: &[u8]) -> Result<DynamicImage, String> {
    if is_jxl_bytes(bytes) {
        return decode_jxl_bytes(bytes);
    }
    match image::load_from_memory(bytes) {
        Ok(img) => Ok(img),
        Err(img_err) => decode_jxl_bytes(bytes).map_err(|_| format!("img decode err: {img_err}")),
    }
}

fn is_not_found_img_err(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("http 404") || low.contains("http 410")
}

async fn fetch_image_bytes(
    http: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let resp = http
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("img http err: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("img HTTP {}", resp.status()));
    }
    if let Some(ct) = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let ct_low = ct.to_ascii_lowercase();
        if ct_low.starts_with("text/")
            || ct_low.contains("json")
            || ct_low.contains("html")
        {
            return Err(format!("non-image content-type: {ct}"));
        }
    }
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err("img exceeds 15 MB limit".to_string());
    }
    let bytes = resp.bytes().await.map_err(|e| format!("img read err: {e}"))?;
    if bytes.len() > max_bytes {
        return Err("img exceeds 15 MB limit".to_string());
    }
    Ok(bytes.to_vec())
}

async fn fetch_and_decode_image(
    http: &reqwest::Client,
    url: &str,
) -> Result<DynamicImage, String> {
    const MAX_IMG_BYTES: usize = 15 * 1024 * 1024;
    let candidates = image_fetch_candidates(url);
    let mut non_404_err: Option<String> = None;
    let mut last_404_err: Option<String> = None;

    for cand_url in &candidates {
        match fetch_image_bytes(http, cand_url, MAX_IMG_BYTES).await {
            Ok(bytes) => {
                match tokio::task::spawn_blocking(move || decode_image_bytes(&bytes)).await {
                    Ok(Ok(img)) => return Ok(img),
                    Ok(Err(e)) => {
                        if non_404_err.is_none() {
                            non_404_err = Some(e);
                        }
                    }
                    Err(e) => {
                        if non_404_err.is_none() {
                            non_404_err = Some(format!("img decode join: {e}"));
                        }
                    }
                }
            }
            Err(e) => {
                if is_not_found_img_err(&e) {
                    if last_404_err.is_none() {
                        last_404_err = Some(e);
                    }
                } else if non_404_err.is_none() {
                    non_404_err = Some(e);
                }
            }
        }
    }

    Err(non_404_err
        .or(last_404_err)
        .unwrap_or_else(|| "img fetch failed".to_string()))
}

fn spawn_full_image_fetch(deps: &WorkerDeps, url: String) {
    let clean = url.trim().to_string();
    if !(clean.starts_with("https://") || clean.starts_with("http://")) {
        deps.emit(AppEvent::FullImageFailed {
            url: clean,
            error: "URL ảnh không hợp lệ.".to_string(),
        });
        return;
    }
    let http = deps.http.clone();
    let sem = deps.img_sem.clone();
    let event_tx = deps.event_tx.clone();
    let repaint = deps.repaint.clone();
    tokio::spawn(async move {
        let _permit = sem.acquire_owned().await;
        match load_or_fetch_full_image(&http, &clean).await {
            Ok((width, height, rgba)) => {
                let _ = event_tx.send(AppEvent::FullImageReady {
                    url: clean,
                    width,
                    height,
                    rgba,
                });
                (repaint)();
            }
            Err(error) => {
                let _ = event_tx.send(AppEvent::FullImageFailed { url: clean, error });
                (repaint)();
            }
        }
    });
}

async fn load_or_fetch_full_image(
    http: &reqwest::Client,
    url: &str,
) -> Result<(usize, usize, Vec<u8>), String> {
    let (http_url, _, _) = parse_sprite_meta(url);
    let dyn_img = fetch_and_decode_image(http, http_url).await?;
    tokio::task::spawn_blocking(move || resize_media_rgba(dyn_img, 2048))
        .await
        .map_err(|e| format!("full img resize join: {e}"))
}

async fn load_or_fetch_image(
    http: &reqwest::Client,
    url: &str,
    is_avatar: bool,
) -> Result<(usize, usize, Vec<u8>), String> {
    let (http_url, frames, _) = parse_sprite_meta(url);
    let is_osm_tile = http_url.starts_with("https://tile.openstreetmap.org/");
    let cache_dir = Storage::data_dir().join("avatars");
    let hash = format!("{:x}", Md5::digest(url.as_bytes()));
    let suffix = if is_avatar {
        "a64"
    } else if frames > 1 {
        "sp"
    } else if is_osm_tile {
        "osm"
    } else {
        "m260"
    };
    let cache_path = cache_dir.join(format!("{hash}_{suffix}.bin"));

    if let Ok(raw_bin) = {
        let p = cache_path.clone();
        tokio::task::spawn_blocking(move || std::fs::read(&p))
            .await
            .unwrap_or(Err(std::io::Error::other("join")))
    } {
        if raw_bin.len() >= 8 {
            let w = u32::from_le_bytes([raw_bin[0], raw_bin[1], raw_bin[2], raw_bin[3]]) as usize;
            let h = u32::from_le_bytes([raw_bin[4], raw_bin[5], raw_bin[6], raw_bin[7]]) as usize;
            let expected_len = w
                .checked_mul(h)
                .and_then(|v| v.checked_mul(4))
                .and_then(|v| v.checked_add(8));
            if w > 0 && h > 0 && expected_len == Some(raw_bin.len()) {
                return Ok((w, h, raw_bin[8..].to_vec()));
            }
        }
    }

    let dyn_img = fetch_and_decode_image(http, http_url).await?;

    let (w, h, rgba) = tokio::task::spawn_blocking(move || {
        if is_avatar {
            make_circular_avatar_rgba(dyn_img, 64)
        } else if frames > 1 {
            resize_sprite_rgba(dyn_img, frames)
        } else if is_osm_tile {
            let rgba_img = dyn_img.to_rgba8();
            (
                rgba_img.width() as usize,
                rgba_img.height() as usize,
                rgba_img.into_raw(),
            )
        } else {
            resize_media_rgba(dyn_img, 260)
        }
    })
    .await
    .map_err(|e| format!("img resize join: {e}"))?;

    let mut bin = Vec::with_capacity(8 + rgba.len());
    bin.extend_from_slice(&(w as u32).to_le_bytes());
    bin.extend_from_slice(&(h as u32).to_le_bytes());
    bin.extend_from_slice(&rgba);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::create_dir_all(&cache_dir);
        let _ = std::fs::write(&cache_path, &bin);
    })
    .await;

    Ok((w, h, rgba))
}

async fn start_qr_flow(ctx: &mut WorkerCtx, internal_tx: &mpsc::UnboundedSender<InternalMsg>) {
    ctx.cancel_qr();
    ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::RequestingQr));
    ctx.log("[QR] Requesting https://wpa.chat.zalo.me/api/login/reqqr ...");

    let qr = match request_qr(&ctx.http, &ctx.imei).await {
        Ok(qr) => {
            ctx.log(format!(
                "[QR] Received QR payload: has_b64={}, has_cnt={}, timeout={}s, retry={}",
                !qr.base64_qr.is_empty(),
                !qr.qr_cnt.is_empty(),
                qr.qr_timeout,
                qr.qr_retry
            ));
            qr
        }
        Err(e) => {
            ctx.log(format!("[QR] Request failed: {e}"));
            ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Error(e)));
            return;
        }
    };

    match render_qr_png_bytes(&qr) {
        Ok(png_bytes) => {
            ctx.emit(AppEvent::QrImageReady { png_bytes });
            ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::WaitingScan));
        }
        Err(e) => {
            ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Error(e)));
            return;
        }
    }

    let (cancel_tx, cancel_rx) = oneshot::channel();
    ctx.qr_cancel = Some(cancel_tx);

    let http = ctx.http.clone();
    let event_tx = ctx.event_tx.clone();
    let repaint = ctx.repaint.clone();
    let itx = internal_tx.clone();

    tokio::spawn(async move {
        run_qr_polling_task(http, qr, event_tx, repaint, itx, cancel_rx).await;
    });
}

async fn run_qr_polling_task(
    http: reqwest::Client,
    mut qr: QrData,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    mut cancel_rx: oneshot::Receiver<()>,
) {
    loop {
        if qr.chk_wait_scan.is_empty() {
            let _ = internal_tx.send(InternalMsg::QrFailed("Missing chk_wait_scan URL".to_string()));
            return;
        }
        let scan_url = format!("{}&lang=vi", qr.chk_wait_scan);
        let timeout_secs = qr.qr_timeout.max(30);
        let mut retries_left = qr.qr_retry.max(3);

        let scan_res = loop {
            tokio::select! {
                _ = &mut cancel_rx => return,
                res = poll_qr_endpoint(&http, &scan_url, timeout_secs) => {
                    match res {
                        Ok(v) => break Ok(v),
                        Err(PollErr::Timeout) if retries_left > 0 => {
                            retries_left -= 1;
                            continue;
                        }
                        Err(PollErr::Fatal(e)) => break Err(e),
                        Err(PollErr::Timeout) => break Err("Hết thời gian chờ quét mã QR".to_string()),
                    }
                }
            }
        };

        let val = match scan_res {
            Ok(v) => v,
            Err(e) => {
                let _ = internal_tx.send(InternalMsg::QrFailed(e));
                return;
            }
        };

        let err_code = val.get("error_code").and_then(val_to_i64).unwrap_or(-1);
        if err_code == -20 {
            if let Some(d) = val.get("data") {
                qr = parse_qr_data(d);
                if let Ok(png_bytes) = render_qr_png_bytes(&qr) {
                    let _ = event_tx.send(AppEvent::QrImageReady { png_bytes });
                    (repaint)();
                    continue;
                }
            }
            let _ = internal_tx.send(InternalMsg::QrFailed("Mã QR đa tầng cần tải lại".to_string()));
            return;
        }
        if err_code != 0 {
            let msg = val
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("QR expired")
                .to_string();
            let _ = internal_tx.send(InternalMsg::QrFailed(format!("{msg} (code {err_code})")));
            return;
        }

        let user_name = val
            .get("data")
            .and_then(|d| d.get("display_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("Zalo Mobile")
            .to_string();
        emit_log(
            &event_tx,
            &repaint,
            format!("[QR] Scanned by '{user_name}', waiting mobile confirmation..."),
        );
        let _ = event_tx.send(AppEvent::AuthPhaseChanged(
            AuthPhase::ScannedWaitingConfirm { user_name },
        ));
        (repaint)();
        break;
    }

    let cfirm_url = format!("{}&lang=vi", qr.chk_wait_cfirm);
    let timeout_secs = qr.qr_timeout.max(30);
    let mut retries_left = qr.qr_retry.max(3);

    let cfirm_res = loop {
        tokio::select! {
            _ = &mut cancel_rx => return,
            res = poll_qr_endpoint(&http, &cfirm_url, timeout_secs) => {
                match res {
                    Ok(v) => break Ok(v),
                    Err(PollErr::Timeout) if retries_left > 0 => {
                        retries_left -= 1;
                        continue;
                    }
                    Err(PollErr::Fatal(e)) => break Err(e),
                    Err(PollErr::Timeout) => break Err("Hết thời gian chờ xác nhận trên điện thoại".to_string()),
                }
            }
        }
    };

    match cfirm_res {
        Ok(val) => {
            let err_code = val.get("error_code").and_then(val_to_i64).unwrap_or(-1);
            if err_code == 0 {
                let data = val.get("data").unwrap_or(&Value::Null);
                let zpw_sek = data
                    .get("zpw_sek")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let uid = data.get("uid").map(val_to_str).unwrap_or_default();
                let display_name = data
                    .get("profile")
                    .and_then(|p| p.get("displayName").or_else(|| p.get("zaloName")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                if zpw_sek.is_empty() {
                    let _ = internal_tx.send(InternalMsg::QrFailed(
                        "Xác nhận thành công nhưng thiếu zpw_sek".to_string(),
                    ));
                } else {
                    let _ = internal_tx.send(InternalMsg::QrConfirmed {
                        zpw_sek,
                        uid,
                        display_name,
                    });
                }
            } else {
                let msg = val
                    .get("error_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Đăng nhập bị từ chối")
                    .to_string();
                let _ = internal_tx.send(InternalMsg::QrFailed(format!("{msg} (code {err_code})")));
            }
        }
        Err(e) => {
            let _ = internal_tx.send(InternalMsg::QrFailed(e));
        }
    }
}

enum PollErr {
    Timeout,
    Fatal(String),
}

async fn poll_qr_endpoint(
    http: &reqwest::Client,
    url: &str,
    timeout_secs: u64,
) -> Result<Value, PollErr> {
    let resp = http
        .get(url)
        .timeout(Duration::from_secs(timeout_secs + 10))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                PollErr::Timeout
            } else {
                PollErr::Fatal(format!("Network error: {e}"))
            }
        })?;
    if resp.status().as_u16() == 408 {
        return Err(PollErr::Timeout);
    }
    let text = resp
        .text()
        .await
        .map_err(|e| PollErr::Fatal(format!("Read error: {e}")))?;
    let val: Value =
        serde_json::from_str(&text).map_err(|e| PollErr::Fatal(format!("JSON error: {e}")))?;
    let ec = val.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec == 408 || ec == -10 {
        return Err(PollErr::Timeout);
    }
    Ok(val)
}

fn parse_qr_data(d: &Value) -> QrData {
    QrData {
        base64_qr: d
            .get("base64_qr")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        chk_wait_scan: d
            .get("chk_wait_scan")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        chk_wait_cfirm: d
            .get("chk_wait_cfirm")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        qr_timeout: d.get("qr_timeout").and_then(|v| v.as_u64()).unwrap_or(30),
        qr_retry: d.get("qr_retry").and_then(|v| v.as_u64()).unwrap_or(3) as u32,
        qr_cnt: d
            .get("qr_cnt")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        token_id: d
            .get("token_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

async fn request_qr(http: &reqwest::Client, imei: &str) -> Result<QrData, String> {
    let enc = ParamsEncryptor::new(imei, now_ms())?;
    let payload = json!({
        "language": "vi",
        "client_time": now_secs(),
        "imei": imei,
        "computer_name": computer_name(),
        "logged_uids": "",
        "self_g": 0,
        "qr_form": 0
    });
    let params = enc.build_signed_params("reqqr", &payload.to_string())?;
    let url = format!("{AUTH_DOMAIN}/api/login/reqqr");

    let resp = http
        .get(&url)
        .query(&params)
        .send()
        .await
        .map_err(|e| format!("HTTP reqqr failed: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Read reqqr failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}"));
    }

    let root: Value = serde_json::from_str(&body)
        .map_err(|e| format!("Invalid reqqr JSON ({e}): {body}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let msg = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        return Err(format!("reqqr error_code={ec}: {msg}"));
    }

    let data_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = enc.decrypt_resp(s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("Decrypted reqqr JSON parse err ({e}): {dec}"))?
        }
        Some(other) if other.is_object() => other.clone(),
        _ => return Err(format!("Missing data in reqqr response: {body}")),
    };

    let qr_obj = data_val.get("data").unwrap_or(&data_val);
    Ok(parse_qr_data(qr_obj))
}

async fn fetch_login_info(
    http: &reqwest::Client,
    imei: &str,
    zpw_sek: &str,
) -> Result<SessionInfo, String> {
    let enc = ParamsEncryptor::new(imei, now_ms())?;
    let payload = json!({
        "imei": imei,
        "computer_name": computer_name(),
        "language": "vi",
        "ts": now_ms()
    });
    let params = enc.build_signed_params("getlogininfo", &payload.to_string())?;
    let url = format!("{AUTH_DOMAIN}/api/login/getLoginInfo");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={zpw_sek}"))
        .query(&params)
        .send()
        .await
        .map_err(|e| format!("getLoginInfo HTTP err: {e}"))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| format!("getLoginInfo read err: {e}"))?;
    if !status.is_success() {
        return Err(format!("getLoginInfo HTTP {status}: {body}"));
    }

    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("getLoginInfo JSON err ({e}): {body}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let msg = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Session invalid");
        return Err(format!("getLoginInfo error_code={ec}: {msg}"));
    }

    let data_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = enc.decrypt_resp(s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("getLoginInfo decrypt JSON err ({e}): {dec}"))?
        }
        Some(other) if other.is_object() => other.clone(),
        _ => return Err(format!("Missing data in getLoginInfo: {body}")),
    };

    let info = data_val.get("data").unwrap_or(&data_val);
    let zpw_enk = info
        .get("zpw_enk")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if zpw_enk.is_empty() {
        return Err("Missing zpw_enk in getLoginInfo response".to_string());
    }

    let uid = info
        .get("uid")
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "self".to_string());
    let dkey = info.get("dkey").map(val_to_str).unwrap_or_default();
    let display_name = info
        .get("display_name")
        .or_else(|| info.get("zalo_name"))
        .or_else(|| info.get("profile").and_then(|p| p.get("displayName")))
        .and_then(|v| v.as_str())
        .unwrap_or(&uid)
        .to_string();
    let phone_number = info
        .get("phone_number")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let self_avatar_url = info
        .get("avatar")
        .or_else(|| info.get("profile").and_then(|p| p.get("avatar")))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let send2me_id = info
        .get("send2me_id")
        .map(val_to_str)
        .unwrap_or_default();

    let zpw_ws = info
        .get("zpw_ws")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut service_map = HashMap::new();
    if let Some(obj) = info.get("zpw_service_map_v3").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let urls: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect();
                service_map.insert(k.clone(), urls);
            }
        }
    }

    Ok(SessionInfo {
        uid,
        dkey,
        display_name,
        phone_number,
        self_avatar_url,
        send2me_id,
        imei: imei.to_string(),
        zpw_sek: zpw_sek.to_string(),
        zpw_enk,
        zpw_ws,
        service_map,
    })
}

async fn activate_session(
    ctx: &mut WorkerCtx,
    session: SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    ctx.cancel_qr();
    ctx.cancel_ws();

    if let Ok(mut st) = ctx.storage.lock() {
        if let Some(prev_uid) = st.get_kv("uid").filter(|s| !s.is_empty()) {
            if prev_uid != session.uid {
                ctx.log(format!(
                    "[AUTH] Account switched ({prev_uid} -> {}), clearing local cache",
                    session.uid
                ));
                let _ = st.clear_account_data();
            }
        }
        let _ = st.set_kv("zpw_sek", &session.zpw_sek);
        let _ = st.set_kv("uid", &session.uid);
        if !session.display_name.is_empty() && session.display_name != session.uid {
            let _ = st.set_kv("display_name", &session.display_name);
        }
        if !session.send2me_id.is_empty() {
            let _ = st.set_kv("send2me_id", &session.send2me_id);
        }
    }

    // Seed Zalo PC auth domains in shared CookieStore so backup/media downloads have session cookies.
    for (url_str, domain) in [
        ("https://chat.zalo.me/", "chat.zalo.me"),
        ("https://zalo.me/", "zalo.me"),
        ("https://zaloapp.com/", "zaloapp.com"),
    ] {
        if let Ok(u) = url::Url::parse(url_str) {
            ctx.cookie_jar.add_cookie_str(
                &format!("zpw_sek={}; Domain={domain}; Path=/; Secure", session.zpw_sek),
                &u,
            );
        }
    }

    ctx.log(format!(
        "[AUTH] Logged in uid={} ({}) | ws_urls={} | send2me={}",
        session.uid,
        session.display_name,
        session.zpw_ws.len(),
        if session.send2me_id.is_empty() { "none" } else { &session.send2me_id }
    ));

    ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Authenticated));
    ctx.emit(AppEvent::LoggedIn {
        uid: session.uid.clone(),
        display_name: session.display_name.clone(),
        avatar_url: session.self_avatar_url.clone(),
    });
    if !session.self_avatar_url.is_empty() {
        spawn_image_fetch(&ctx.deps(), session.self_avatar_url.clone(), true);
    }

    ctx.session = Some(session.clone());

    sync_all_data(ctx, &session, internal_tx, false).await;

    let (ws_cancel_tx, ws_cancel_rx) = oneshot::channel();
    ctx.ws_cancel = Some(ws_cancel_tx);
    let (ws_repull_tx, ws_repull_rx) = mpsc::unbounded_channel();
    ctx.ws_repull_tx = Some(ws_repull_tx);

    let ws_session = ctx.session.clone().unwrap_or(session);
    let ws_storage = ctx.storage.clone();
    let ws_event_tx = ctx.event_tx.clone();
    let ws_repaint = ctx.repaint.clone();
    let ws_itx = internal_tx.clone();
    let ws_async_files = ctx.async_files.clone();

    tokio::spawn(async move {
        run_ws_loop(
            ws_session,
            ws_storage,
            ws_event_tx,
            ws_repaint,
            ws_itx,
            ws_async_files,
            ws_cancel_rx,
            ws_repull_rx,
        )
        .await;
    });
}

async fn sync_all_data(
    ctx: &mut WorkerCtx,
    session: &SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    full_mode: bool,
) {
    ctx.emit(AppEvent::SyncStatusChanged(if full_mode {
        "Đang đồng bộ sâu toàn bộ dữ liệu...".to_string()
    } else {
        "Đang đồng bộ hồ sơ & hội thoại...".to_string()
    }));

    let mut profile_batch: Vec<(String, String, String)> = Vec::new();

    // 1. Self profile (/api/social/profile/me-v2)
    match fetch_self_profile(&ctx.http, session).await {
        Ok((name, avatar_url)) => {
            ctx.log(format!("[SYNC] Self profile loaded: name='{name}', has_avt={}", !avatar_url.is_empty()));
            if !name.is_empty() || !avatar_url.is_empty() {
                profile_batch.push((session.uid.clone(), name.clone(), avatar_url.clone()));
            }
            if let Ok(st) = ctx.storage.lock() {
                if !name.is_empty() {
                    let _ = st.set_kv("display_name", &name);
                }
                if !avatar_url.is_empty() {
                    let _ = st.set_kv("self_avatar_url", &avatar_url);
                }
            }
            if let Some(s) = ctx.session.as_mut() {
                if !name.is_empty() {
                    s.display_name = name.clone();
                }
                if !avatar_url.is_empty() {
                    s.self_avatar_url = avatar_url.clone();
                }
            }
            ctx.emit(AppEvent::SelfProfileUpdated {
                display_name: name,
                avatar_url: avatar_url.clone(),
            });
            if !avatar_url.is_empty() {
                spawn_image_fetch(&ctx.deps(), avatar_url, true);
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Self profile error: {e}")),
    }

    // 2. Friends, Groups & Cloud của tôi
    let mut all_convs = Vec::new();
    if !session.send2me_id.is_empty() {
        all_convs.push(Conversation {
            id: session.send2me_id.clone(),
            peer_id: session.send2me_id.clone(),
            name: "Cloud của tôi".to_string(),
            is_group: false,
            is_pinned: true,
            last_message: "Lưu trữ đám mây cá nhân".to_string(),
            last_ts: 0,
            unread_count: 0,
            avatar_url: String::new(),
        });
    }

    match fetch_friends(&ctx.http, session).await {
        Ok(friends) => {
            ctx.log(format!("[SYNC] Loaded {} friends", friends.len()));
            for f in &friends {
                profile_batch.push((f.peer_id.clone(), f.name.clone(), f.avatar_url.clone()));
            }
            all_convs.extend(friends);
        }
        Err(e) => ctx.log(format!("[SYNC] Friends fetch error: {e}")),
    }

    let mut group_peer_ids: Vec<String> = Vec::new();
    match fetch_groups(&ctx.http, session).await {
        Ok(groups) => {
            ctx.log(format!("[SYNC] Loaded {} groups", groups.len()));
            for g in &groups {
                group_peer_ids.push(g.peer_id.clone());
            }
            all_convs.extend(groups);
        }
        Err(e) => ctx.log(format!("[SYNC] Groups fetch error: {e}")),
    }

    if let Ok(mut st) = ctx.storage.lock() {
        if !all_convs.is_empty() {
            let _ = st.upsert_conversations(&all_convs);
        }
        if !profile_batch.is_empty() {
            let _ = st.upsert_user_profiles(&profile_batch);
        }
    }

    // 3. Resolve group member profiles (/api/group/getgi/v2 -> currentMems)
    if !group_peer_ids.is_empty() {
        let sem = Arc::new(Semaphore::new(4));
        let (rtx, mut rrx) = mpsc::unbounded_channel::<(String, String, String, Vec<(String, String, String)>)>();
        for gid in group_peer_ids.iter().take(60) {
            let sem = sem.clone();
            let http = ctx.http.clone();
            let sess = session.clone();
            let gid = gid.clone();
            let rtx = rtx.clone();
            tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                if let Ok((gname, gavatar, mems)) = fetch_group_detail_and_members(&http, &sess, &gid).await {
                    let _ = rtx.send((gid, gname, gavatar, mems));
                }
            });
        }
        drop(rtx);

        let mut member_profiles: Vec<(String, String, String)> = Vec::new();
        while let Some((gid, gname, gavatar, mems)) = rrx.recv().await {
            if !gname.is_empty() || !gavatar.is_empty() {
                if let Ok(st) = ctx.storage.lock() {
                    let _ = st.update_conversation_profile(&format!("g{gid}"), &gid, true, &gname, &gavatar);
                }
            }
            member_profiles.extend(mems);
        }
        if !member_profiles.is_empty() {
            ctx.log(format!("[SYNC] Cached {} group member profiles", member_profiles.len()));
            if let Ok(mut st) = ctx.storage.lock() {
                let _ = st.upsert_user_profiles(&member_profiles);
            }
        }
    }

    // 4. Pinned conversations (/api/pinconvers/list)
    match fetch_pinned_conversations(&ctx.http, session).await {
        Ok(pinned) => {
            ctx.log(format!("[SYNC] Pinned conversations: {}", pinned.len()));
            if let Ok(mut st) = ctx.storage.lock() {
                let _ = st.set_pinned_conversations(&pinned);
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Pinned list error: {e}")),
    }

    // 5. Manual unread marks (/api/conv/getUnreadMark)
    match fetch_unread_marks(&ctx.http, session).await {
        Ok(unreads) => {
            ctx.log(format!("[SYNC] Unread marks: {}", unreads.len()));
            if let Ok(mut st) = ctx.storage.lock() {
                st.set_manual_unread_marks(&unreads);
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Unread marks error: {e}")),
    }

    // 6. Archived chat list (/api/archivedchat/list) — log only; never spawn unnamed dead stubs
    match fetch_archived_chats(&ctx.http, session).await {
        Ok(archived) => {
            if !archived.is_empty() {
                ctx.log(format!("[SYNC] Archived conversations reported: {}", archived.len()));
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Archived list error: {e}")),
    }

    let mut touched_convs: HashSet<String> = HashSet::new();

    // 7. My Cloud history (send2me_id)
    if !session.send2me_id.is_empty() {
        match fetch_cloud_history(&ctx.http, session, &session.send2me_id, &session.send2me_id, false, true, None).await {
            Ok(cloud_msgs) if !cloud_msgs.is_empty() => {
                ctx.log(format!("[SYNC] Cloud của tôi loaded {} msgs", cloud_msgs.len()));
                touched_convs.insert(session.send2me_id.clone());
                if let Ok(mut st) = ctx.storage.lock() {
                    let _ = st.insert_messages_batch(&cloud_msgs);
                }
            }
            Ok(_) => {}
            Err(e) => ctx.log(format!("[SYNC] Cloud của tôi error: {e}")),
        }
    }

    let (convs_for_preload, local_latest) = ctx
        .storage
        .lock()
        .ok()
        .map(|st| {
            (
                st.load_conversations().unwrap_or_else(|_| all_convs.clone()),
                st.get_latest_msg_ids_by_conv(),
            )
        })
        .unwrap_or_else(|| (all_convs.clone(), HashMap::new()));

    // 8. Preload last messages across conversations (/api/preloadconvers/get-last-msgs)
    let use_empty_preload = full_mode || local_latest.is_empty();
    let mut unknown_uids = Vec::new();
    let mut unknown_gids = Vec::new();
    match fetch_last_messages_preview(
        &ctx.http,
        session,
        &convs_for_preload,
        &local_latest,
        use_empty_preload,
        &ctx.event_tx,
        &ctx.repaint,
    )
    .await
    {
        Ok((preloaded, sticker_refs, clear_unreads)) => {
            ctx.log(format!(
                "[SYNC] Preloaded {} recent messages + {} clearUnreads",
                preloaded.len(),
                clear_unreads.len()
            ));
            if let Ok(st) = ctx.storage.lock() {
                for (cid, _pid, _is_grp, last_mid) in clear_unreads {
                    st.update_last_seen_msg_id(&cid, &last_mid);
                }
                for mut m in preloaded {
                    if !m.is_self && m.sender_name.is_empty() && !m.sender_id.is_empty() {
                        if let Some(name) = st.get_user_name(&m.sender_id) {
                            m.sender_name = name;
                        }
                    }
                    let _ = st.insert_message(&m);
                    let is_group = m.conv_id.starts_with('g');
                    let peer_id = m.conv_id.trim_start_matches('g').to_string();
                    if is_group {
                        if let Some(existing) = st.get_conversation(&m.conv_id) {
                            if existing.name.is_empty() || existing.name == existing.peer_id || existing.name == existing.id {
                                unknown_gids.push(existing.peer_id);
                            }
                        } else {
                            st.ensure_conversation_stub(&m.conv_id, &peer_id, true);
                            unknown_gids.push(peer_id);
                        }
                    } else if let Some(existing) = st.get_conversation(&m.conv_id) {
                        if existing.name.is_empty() || existing.name == existing.peer_id || existing.name == existing.id {
                            unknown_uids.push(existing.peer_id);
                        }
                    } else {
                        st.ensure_conversation_stub(&m.conv_id, &peer_id, false);
                        unknown_uids.push(peer_id);
                    }
                    touched_convs.insert(m.conv_id.clone());
                }
            }
            if !sticker_refs.is_empty() {
                let _ = internal_tx.send(InternalMsg::StickersDiscovered(sticker_refs));
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Preload last-msgs error: {e}")),
    }

    // 9. Cross-device seen state (/api/preloadconvers/get-last-seen)
    let mut seen_groups = Vec::new();
    let mut seen_oneone = Vec::new();
    for c in convs_for_preload.iter().take(100) {
        if c.is_group {
            seen_groups.push(c.peer_id.clone());
        } else if c.peer_id != session.send2me_id {
            seen_oneone.push(c.peer_id.clone());
        }
    }
    match fetch_last_seen(&ctx.http, session, &seen_groups, &seen_oneone).await {
        Ok(seen_entries) => {
            if !seen_entries.is_empty() {
                ctx.log(format!("[SYNC] Cross-device last-seen entries: {}", seen_entries.len()));
                if let Ok(st) = ctx.storage.lock() {
                    for (cid, _pid, _is_grp, last_mid) in seen_entries {
                        st.update_last_seen_msg_id(&cid, &last_mid);
                    }
                }
            }
        }
        Err(e) => ctx.log(format!("[SYNC] get-last-seen error: {e}")),
    }

    // 10. Group Cloud + Media Store history sync (/api/cm/getrecentv2 + /api/mediastore/preview & list) across ALL active groups
    if !group_peer_ids.is_empty() {
        let sem = Arc::new(Semaphore::new(4));
        let (gtx, mut grx) = mpsc::unbounded_channel::<(String, Vec<ChatMessage>)>();
        for gid in &group_peer_ids {
            let sem = sem.clone();
            let http = ctx.http.clone();
            let sess = session.clone();
            let gid = gid.clone();
            let gtx = gtx.clone();
            tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                let conv_id = format!("g{gid}");
                let mut group_msgs = Vec::new();
                if let Ok(cloud) = fetch_cloud_history(&http, &sess, &conv_id, &gid, true, false, None).await {
                    group_msgs.extend(cloud);
                }
                if let Ok(ms) = fetch_group_mediastore_preview(&http, &sess, &conv_id, &gid).await {
                    group_msgs.extend(ms);
                }
                if full_mode {
                    if let Ok(all_ms) = fetch_group_mediastore_list_all(&http, &sess, &conv_id, &gid, 2).await {
                        group_msgs.extend(all_ms);
                    }
                }
                if !group_msgs.is_empty() {
                    let _ = gtx.send((conv_id, group_msgs));
                }
            });
        }
        drop(gtx);
        while let Some((conv_id, group_msgs)) = grx.recv().await {
            ctx.log(format!("[SYNC] Group {conv_id} synced {} historical/media items", group_msgs.len()));
            touched_convs.insert(conv_id);
            if let Ok(mut st) = ctx.storage.lock() {
                let _ = st.insert_messages_batch(&group_msgs);
            }
        }
    }

    if !unknown_uids.is_empty() {
        unknown_uids.sort();
        unknown_uids.dedup();
        let _ = internal_tx.send(InternalMsg::UnknownUidsDiscovered(unknown_uids));
    }
    if !unknown_gids.is_empty() {
        unknown_gids.sort();
        unknown_gids.dedup();
        let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(unknown_gids));
    }

    // 11. Final reconciliation: backfill sender names, conversation timestamps, and unread badges
    if let Ok(mut st) = ctx.storage.lock() {
        let backfilled = st.backfill_missing_sender_names();
        if backfilled > 0 {
            ctx.log(format!("[SYNC] Backfilled {backfilled} missing sender names"));
        }
        st.reconcile_conversation_timestamps();
        st.reconcile_unread_counts();
        let pruned = st.prune_ghost_conversations();
        if pruned > 0 {
            ctx.log(format!("[SYNC] Pruned {pruned} unnamed empty ghost conversations"));
        }

        let active_cid = ctx
            .active_conv_id
            .lock()
            .ok()
            .and_then(|g| g.clone());
        if let Some(cid) = active_cid {
            if touched_convs.contains(&cid) {
                if let Ok(msgs) = st.load_messages(&cid, 500) {
                    ctx.emit(AppEvent::MessagesLoaded { conv_id: cid, messages: msgs });
                }
            }
        }
        st.shrink_memory();
        if let Ok(merged) = st.load_conversations() {
            let mut missing_groups = Vec::new();
            for c in &merged {
                if c.is_group && (c.name.is_empty() || c.name == c.peer_id || c.name == c.id) {
                    missing_groups.push(c.peer_id.clone());
                }
            }
            if !missing_groups.is_empty() {
                let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(missing_groups));
            }
            for c in merged.iter().take(25) {
                if !c.avatar_url.is_empty() {
                    spawn_image_fetch(&ctx.deps(), c.avatar_url.clone(), true);
                }
            }
            let total_msgs = st.total_message_count();
            ctx.log(format!(
                "[SYNC] Reconciliation complete: {} convs, {} total cached messages",
                merged.len(),
                total_msgs
            ));
            ctx.emit(AppEvent::ConversationsLoaded(merged));
        }
    }

    ctx.emit(AppEvent::SyncStatusChanged("Đã đồng bộ đầy đủ".to_string()));
}

async fn refresh_pins_and_unreads(deps: &WorkerDeps, session: &SessionInfo) {
    if let Ok(pinned) = fetch_pinned_conversations(&deps.http, session).await {
        if let Ok(mut st) = deps.storage.lock() {
            let _ = st.set_pinned_conversations(&pinned);
        }
    }
    if let Ok(unreads) = fetch_unread_marks(&deps.http, session).await {
        if let Ok(mut st) = deps.storage.lock() {
            st.set_manual_unread_marks(&unreads);
        }
    }
    let (groups, oneone) = deps
        .storage
        .lock()
        .ok()
        .and_then(|st| st.load_conversations().ok())
        .map(|convs| {
            let mut g = Vec::new();
            let mut o = Vec::new();
            for c in convs.iter().take(100) {
                if c.is_group {
                    g.push(c.peer_id.clone());
                } else if c.peer_id != session.send2me_id {
                    o.push(c.peer_id.clone());
                }
            }
            (g, o)
        })
        .unwrap_or_default();
    if let Ok(entries) = fetch_last_seen(&deps.http, session, &groups, &oneone).await {
        if let Ok(mut st) = deps.storage.lock() {
            for (cid, _pid, _is_grp, last_mid) in entries {
                st.update_last_seen_msg_id(&cid, &last_mid);
            }
            st.reconcile_unread_counts();
            if let Ok(convs) = st.load_conversations() {
                deps.emit(AppEvent::ConversationsLoaded(convs));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_load_older_history(
    http: reqwest::Client,
    session: SessionInfo,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    ws_repull: Option<mpsc::UnboundedSender<WsControlCmd>>,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    is_send2me: bool,
    oldest_msg_id: String,
) {
    let before = storage
        .lock()
        .ok()
        .map(|st| st.count_messages_for_conv(&conv_id))
        .unwrap_or(0);

    let db_oldest = storage
        .lock()
        .ok()
        .and_then(|st| st.get_oldest_msg_id(&conv_id))
        .unwrap_or(oldest_msg_id);
    let cursor = if db_oldest.trim().is_empty() {
        None
    } else {
        Some(db_oldest.as_str())
    };

    if is_group {
        let mut collected = Vec::new();
        let (c_res, p_res, l_res) = tokio::join!(
            fetch_cloud_history(&http, &session, &conv_id, &peer_id, true, false, cursor),
            fetch_group_mediastore_preview(&http, &session, &conv_id, &peer_id),
            fetch_group_mediastore_list_all(&http, &session, &conv_id, &peer_id, 3)
        );
        if let Ok(v) = c_res {
            collected.extend(v);
        }
        if let Ok(v) = p_res {
            collected.extend(v);
        }
        if let Ok(v) = l_res {
            collected.extend(v);
        }
        if let Ok(mut st) = storage.lock() {
            let _ = st.insert_messages_batch(&collected);
            st.backfill_missing_sender_names();
            st.reconcile_conversation_timestamps();
            st.reconcile_unread_counts();
            if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                let _ = event_tx.send(AppEvent::MessagesLoaded {
                    conv_id: conv_id.clone(),
                    messages: merged,
                });
            }
            if let Ok(convs) = st.load_conversations() {
                let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
            }
        }
        let after = storage
            .lock()
            .ok()
            .map(|st| st.count_messages_for_conv(&conv_id))
            .unwrap_or(before);
        let added = after.saturating_sub(before);
        let note = if added > 0 {
            format!("Đã tải thêm {added} tin nhắn / file / ảnh cũ của nhóm")
        } else {
            "Đã đồng bộ hết lịch sử máy chủ Zalo lưu cho nhóm này (tin nhắn chữ cũ hơn nằm trên điện thoại)".to_string()
        };
        emit_log(&event_tx, &repaint, format!("[SYNC] LoadOlderHistory {conv_id}: +{added}"));
        let _ = event_tx.send(AppEvent::HistoryLoadDone { conv_id, added, note });
        (repaint)();
    } else if is_send2me {
        if let Ok(cloud) = fetch_cloud_history(&http, &session, &conv_id, &peer_id, false, true, cursor).await {
            if let Ok(mut st) = storage.lock() {
                let _ = st.insert_messages_batch(&cloud);
                st.reconcile_conversation_timestamps();
                if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                    let _ = event_tx.send(AppEvent::MessagesLoaded {
                        conv_id: conv_id.clone(),
                        messages: merged,
                    });
                }
            }
        }
        let after = storage
            .lock()
            .ok()
            .map(|st| st.count_messages_for_conv(&conv_id))
            .unwrap_or(before);
        let added = after.saturating_sub(before);
        let note = if added > 0 {
            format!("Đã tải thêm {added} mục từ Cloud của tôi")
        } else {
            "Cloud của tôi đã đồng bộ hết dữ liệu máy chủ".to_string()
        };
        let _ = event_tx.send(AppEvent::HistoryLoadDone { conv_id, added, note });
        (repaint)();
    } else {
        if let Ok((mut preloaded, _, clear_unreads)) = fetch_last_messages_preview(
            &http,
            &session,
            &[],
            &HashMap::new(),
            true,
            &event_tx,
            &repaint,
        )
        .await
        {
            if let Ok(mut st) = storage.lock() {
                for (cid, _pid, _is_grp, last_mid) in clear_unreads {
                    st.update_last_seen_msg_id(&cid, &last_mid);
                }
                for m in &mut preloaded {
                    if !m.is_self && m.sender_name.is_empty() {
                        if let Some(name) = st.get_user_name(&m.sender_id) {
                            m.sender_name = name;
                        }
                    }
                }
                let _ = st.insert_messages_batch(&preloaded);
                st.backfill_missing_sender_names();
                st.reconcile_conversation_timestamps();
                st.reconcile_unread_counts();
                if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                    let _ = event_tx.send(AppEvent::MessagesLoaded {
                        conv_id: conv_id.clone(),
                        messages: merged,
                    });
                }
                if let Ok(convs) = st.load_conversations() {
                    let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
                }
            }
        }
        if let Some(tx) = ws_repull {
            let _ = tx.send(WsControlCmd::Repull);
        }
        let after = storage
            .lock()
            .ok()
            .map(|st| st.count_messages_for_conv(&conv_id))
            .unwrap_or(before);
        let added = after.saturating_sub(before);
        let note = if added > 0 {
            format!("Đã đồng bộ thêm {added} tin nhắn 1-1 từ hàng đợi máy chủ")
        } else {
            "Đã đồng bộ hết tin nhắn 1-1 trên máy chủ Zalo (lịch sử cũ hơn chỉ lưu trên điện thoại / CrossDB)".to_string()
        };
        let _ = event_tx.send(AppEvent::HistoryLoadDone { conv_id, added, note });
        (repaint)();
    }
}

async fn fetch_self_profile(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<(String, String), String> {
    let domain = session.domain_for("profile", DEFAULT_PROFILE_DOMAIN);
    let payload = json!({
        "avatar_size": 120,
        "imei": session.imei
    });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/social/profile/me-v2");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("os", "0".to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("me-v2 HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("me-v2 HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("me-v2 read err: {e}"))?;
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("me-v2 JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("me-v2 error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).map_err(|e| format!("me-v2 decrypt JSON: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Err("Missing data in me-v2".to_string()),
    };

    let prof = dec_val
        .get("profile")
        .or_else(|| dec_val.get("data").and_then(|d| d.get("profile")))
        .or_else(|| dec_val.get("data"))
        .unwrap_or(&dec_val);

    let name = prof
        .get("displayName")
        .or_else(|| prof.get("zaloName"))
        .or_else(|| prof.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let avatar = prof
        .get("avatar")
        .or_else(|| prof.get("avatarUrl"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok((name, avatar))
}

async fn fetch_pinned_conversations(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<Vec<String>, String> {
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let payload = json!({ "imei": session.imei });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/pinconvers/list");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("pinconvers HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("pinconvers HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("pinconvers read err: {e}"))?;
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("pinconvers JSON err: {e}"))?;
    if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
        return Ok(Vec::new());
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };

    let data_obj = dec_val.get("data").unwrap_or(&dec_val);
    let mut ids = Vec::new();
    if let Some(arr) = data_obj.get("conversations").and_then(|v| v.as_array()) {
        for x in arr {
            let raw = val_to_str(x);
            let is_grp = raw.trim().starts_with('g');
            let canon = canonical_conv_id(&raw, is_grp);
            if !canon.is_empty() {
                ids.push(canon);
            }
        }
    }
    Ok(ids)
}

pub fn parse_unread_marks_value(dec_val: &Value) -> Vec<String> {
    let mut outer_obj = dec_val.get("data").unwrap_or(dec_val);
    if let Some(inner) = outer_obj.get("data") {
        outer_obj = inner;
    }
    let owned: Value;
    if let Some(s) = outer_obj.as_str() {
        owned = serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null);
        outer_obj = &owned;
    }
    let data_obj = outer_obj.get("data").unwrap_or(outer_obj);
    let mut ids = Vec::new();
    if let Some(arr) = data_obj.get("convsGroup").and_then(|v| v.as_array()) {
        for item in arr {
            let raw = item
                .get("id")
                .or_else(|| item.get("convId"))
                .map(val_to_str)
                .unwrap_or_else(|| val_to_str(item));
            if !raw.is_empty() && raw != "0" {
                ids.push(if raw.starts_with('g') { raw } else { format!("g{raw}") });
            }
        }
    }
    if let Some(arr) = data_obj.get("convsUser").and_then(|v| v.as_array()) {
        for item in arr {
            let raw = item
                .get("id")
                .or_else(|| item.get("convId"))
                .map(val_to_str)
                .unwrap_or_else(|| val_to_str(item));
            let clean = canonical_conv_id(&raw, false);
            if !clean.is_empty() {
                ids.push(clean);
            }
        }
    }
    ids
}

async fn fetch_unread_marks(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<Vec<String>, String> {
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let enc = session_encode_aes(&session.zpw_enk, "{}")?;
    let url = format!("{domain}/api/conv/getUnreadMark");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("getUnreadMark HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("getUnreadMark HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("getUnreadMark read err: {e}"))?;
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("getUnreadMark JSON err: {e}"))?;
    if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
        return Ok(Vec::new());
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };

    Ok(parse_unread_marks_value(&dec_val))
}

#[cfg(test)]
pub fn parse_clear_unreads_threads(dec_val: &Value) -> Vec<(String, String, bool)> {
    parse_clear_unreads_entries(dec_val)
        .into_iter()
        .map(|(cid, pid, is_grp, _)| (cid, pid, is_grp))
        .collect()
}

pub fn parse_clear_unreads_entries(dec_val: &Value) -> Vec<(String, String, bool, String)> {
    let mut best_by_conv: HashMap<String, (String, bool, String)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut cur = dec_val.clone();

    for _ in 0..5 {
        if let Value::String(s) = &cur {
            let trimmed = s.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    cur = parsed;
                    continue;
                }
            }
            break;
        }
        if let Value::Object(map) = &cur {
            for key in ["clearUnreads", "clearUnreadInfo"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for item in arr {
                        let id_to = item.get("idTo").map(val_to_str).unwrap_or_default();
                        if id_to.is_empty() || id_to == "0" {
                            continue;
                        }
                        let explicit_group =
                            item.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0;
                        let is_group = explicit_group || id_to.starts_with('g');
                        let stripped = id_to.trim_start_matches('g');
                        let peer_id = if is_group {
                            stripped.to_string()
                        } else {
                            canonical_conv_id(stripped, false)
                        };
                        let conv_id = if is_group {
                            format!("g{peer_id}")
                        } else {
                            peer_id.clone()
                        };
                        let last_msg_id = item
                            .get("lastMsgId")
                            .map(val_to_str)
                            .unwrap_or_default();
                        if let Some(entry) = best_by_conv.get_mut(&conv_id) {
                            if compare_zalo_msg_id(&last_msg_id, &entry.2)
                                == std::cmp::Ordering::Greater
                            {
                                entry.2 = last_msg_id;
                            }
                        } else {
                            order.push(conv_id.clone());
                            best_by_conv.insert(conv_id, (peer_id, is_group, last_msg_id));
                        }
                    }
                }
            }
            if let Some(next) = map.get("data") {
                if !next.is_null() {
                    cur = next.clone();
                    continue;
                }
            }
        }
        break;
    }

    order
        .into_iter()
        .filter_map(|cid| {
            best_by_conv
                .remove(&cid)
                .map(|(pid, is_grp, lmid)| (cid, pid, is_grp, lmid))
        })
        .collect()
}

fn extract_status_seen_updates(root: &Value, is_group_cmd: bool, self_uid: &str) -> Vec<(String, String)> {
    let mut updates = Vec::new();
    for (cid, _, _, lmid) in parse_clear_unreads_entries(root) {
        if !lmid.is_empty() && lmid != "0" {
            updates.push((cid, lmid));
        }
    }
    let inner = unwrap_zalo_json_layers(root.clone());
    let obj = &inner;
    for key in ["seens", "groupSeens"] {
        if let Some(arr) = obj.get(key).and_then(|v| v.as_array()) {
            let is_grp = is_group_cmd || key == "groupSeens";
            for item in arr {
                let seen_flag = item.get("seen").and_then(val_to_i64).unwrap_or(1) != 0;
                if !seen_flag {
                    continue;
                }
                if let Some(suids) = item.get("seenUids").and_then(|v| v.as_array()) {
                    let includes_self = suids.iter().any(|u| val_to_str(u) == self_uid);
                    if !suids.is_empty() && !includes_self {
                        continue;
                    }
                }
                let raw_tid = item
                    .get("groupId")
                    .or_else(|| item.get("threadId"))
                    .or_else(|| item.get("idTo"))
                    .map(val_to_str)
                    .unwrap_or_default();
                let from_uid = item.get("fromUid").map(val_to_str).unwrap_or_default();
                if !from_uid.is_empty() && from_uid != "0" && from_uid != self_uid && key == "seens" {
                    // Other party saw our message, not us clearing theirs.
                    continue;
                }
                let mid = item
                    .get("lastMsgId")
                    .or_else(|| item.get("msgId"))
                    .map(val_to_str)
                    .unwrap_or_default();
                if !raw_tid.is_empty() && raw_tid != "0" && !mid.is_empty() && mid != "0" {
                    let cid = canonical_conv_id(&raw_tid, is_grp);
                    if !cid.is_empty() {
                        updates.push((cid, mid));
                    }
                }
            }
        }
    }
    if let Some(id_to) = obj.get("idTo").or_else(|| obj.get("threadId")).map(val_to_str) {
        let mid = obj.get("lastMsgId").map(val_to_str).unwrap_or_default();
        if !id_to.is_empty() && id_to != "0" && !mid.is_empty() && mid != "0" {
            let cid = canonical_conv_id(&id_to, is_group_cmd);
            if !cid.is_empty() {
                updates.push((cid, mid));
            }
        }
    }
    updates
}

fn unwrap_zalo_json_layers(mut val: Value) -> Value {
    for _ in 0..5 {
        match val {
            Value::String(ref s) => {
                let t = s.trim();
                if t.starts_with('{') || t.starts_with('[') {
                    if let Ok(parsed) = serde_json::from_str::<Value>(t) {
                        val = parsed;
                        continue;
                    }
                }
                break;
            }
            Value::Object(ref map) => {
                if let Some(inner) = map.get("data") {
                    if !inner.is_null() {
                        val = inner.clone();
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }
    val
}

async fn fetch_last_seen(
    http: &reqwest::Client,
    session: &SessionInfo,
    group_peer_ids: &[String],
    oneone_peer_ids: &[String],
) -> Result<Vec<(String, String, bool, String)>, String> {
    if group_peer_ids.is_empty() && oneone_peer_ids.is_empty() {
        return Ok(Vec::new());
    }
    let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
    let inner_param = json!({
        "group": group_peer_ids,
        "oneone": oneone_peer_ids
    })
    .to_string();
    let payload = json!({ "param": inner_param });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/preloadconvers/get-last-seen");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("get-last-seen HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("get-last-seen HTTP {}", resp.status()));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("get-last-seen read err: {e}"))?;
    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("get-last-seen JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("get-last-seen error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("get-last-seen decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };

    Ok(parse_clear_unreads_entries(&dec_val))
}

async fn fetch_archived_chats(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<Vec<(String, String, bool)>, String> {
    let domain = session.domain_for("label", DEFAULT_LABEL_DOMAIN);
    let payload = json!({ "version": 0, "imei": session.imei });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/archivedchat/list");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("archivedchat HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("archivedchat HTTP {}", resp.status()));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("archivedchat read err: {e}"))?;
    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("archivedchat JSON err: {e}"))?;
    if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
        return Ok(Vec::new());
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };
    let obj = unwrap_zalo_json_layers(dec_val);
    let mut out = Vec::new();
    if let Some(arr) = obj.get("items").and_then(|v| v.as_array()) {
        for item in arr {
            let id = item
                .get("id")
                .or_else(|| item.get("convId"))
                .map(val_to_str)
                .unwrap_or_default();
            if id.is_empty() || id == "0" {
                continue;
            }
            let is_group = id.starts_with('g')
                || item.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0;
            let peer_id = id.trim_start_matches('g').to_string();
            let conv_id = if is_group {
                format!("g{peer_id}")
            } else {
                peer_id.clone()
            };
            out.push((conv_id, peer_id, is_group));
        }
    }
    Ok(out)
}

async fn fetch_last_messages_preview(
    http: &reqwest::Client,
    session: &SessionInfo,
    convs: &[Conversation],
    local_latest: &HashMap<String, String>,
    use_empty_map: bool,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
) -> Result<(Vec<ChatMessage>, Vec<(String, String, i64)>, Vec<(String, String, bool, String)>), String> {
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let mut thread_map = serde_json::Map::new();
    if !use_empty_map {
        for c in convs {
            if thread_map.len() >= 100 {
                break;
            }
            if let Some(mid) = local_latest.get(&c.id) {
                if !mid.is_empty() && mid != "0" {
                    let key = if c.is_group {
                        format!("{}_1", c.peer_id)
                    } else {
                        format!("{}_0", c.peer_id)
                    };
                    thread_map.insert(key, json!(mid));
                }
            }
        }
    }
    let payload = json!({
        "threadIdLocalMsgId": Value::Object(thread_map).to_string(),
        "imei": session.imei
    });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/preloadconvers/get-last-msgs");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("get-last-msgs HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("get-last-msgs HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("get-last-msgs read err: {e}"))?;
    let root: Value = serde_json::from_str(&body)
        .map_err(|e| format!("get-last-msgs JSON err ({e}): {body}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("");
        return Err(format!("get-last-msgs error_code={ec} ({em})"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("get-last-msgs decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok((Vec::new(), Vec::new(), Vec::new())),
    };

    let clear_unreads = parse_clear_unreads_entries(&dec_val);
    let (msgs, sticker_refs) = extract_messages_from_envelope_with_meta(&dec_val, &session.uid, false);
    if msgs.is_empty() && clear_unreads.is_empty() {
        let data_obj = dec_val.get("data").unwrap_or(&dec_val);
        let keys: Vec<String> = data_obj
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        emit_log(
            event_tx,
            repaint,
            format!("[SYNC] get-last-msgs returned 0 msgs (keys={keys:?})"),
        );
    }
    Ok((msgs, sticker_refs, clear_unreads))
}

async fn fetch_cloud_history(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    is_group: bool,
    is_oa: bool,
    oldest_msg_id: Option<&str>,
) -> Result<Vec<ChatMessage>, String> {
    let domain = session.domain_for("group_cloud_message", DEFAULT_GROUP_CLOUD_DOMAIN);
    let clean_id = peer_id.trim_start_matches('g');
    let is_old = oldest_msg_id.is_some();
    let global_mid = oldest_msg_id.unwrap_or("0");
    let mut payload = json!({
        "groupId": clean_id,
        "globalMsgId": global_mid,
        "count": 50,
        "msgIds": [],
        "imei": session.imei,
        "src": -1
    });
    if is_oa {
        payload["isOA"] = json!(1);
    }
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let ep = if is_old { "/api/cm/getoldv2" } else { "/api/cm/getrecentv2" };
    let url = format!("{domain}{ep}");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("{ep} HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("{ep} HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("{ep} read err: {e}"))?;
    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("{ep} JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec == 604 {
        return Ok(Vec::new());
    }
    if ec != 0 {
        return Err(format!("{ep} error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("{ep} decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };

    let (mut msgs, _) = extract_messages_from_envelope_with_meta(&dec_val, &session.uid, is_group);
    for m in &mut msgs {
        m.conv_id = conv_id.to_string();
    }
    msgs.sort_by(|a, b| a.timestamp_ms.cmp(&b.timestamp_ms).then_with(|| a.msg_id.cmp(&b.msg_id)));
    Ok(msgs)
}

pub fn parse_mediastore_page(
    val: &Value,
    conv_id: &str,
    self_uid: &str,
) -> (Vec<ChatMessage>, Option<String>, bool) {
    let unwrapped = unwrap_zalo_json_layers(val.clone());
    let mut last_id = unwrapped
        .get("last_id")
        .or_else(|| unwrapped.get("lastId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty() && s != "0");
    let has_more = unwrapped
        .get("has_more")
        .or_else(|| unwrapped.get("hasMore"))
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            _ => false,
        })
        .unwrap_or(false);

    let arr_opt = unwrapped
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| unwrapped.as_array());
    let Some(arr) = arr_opt else {
        return (Vec::new(), last_id, false);
    };

    let mut msgs = Vec::with_capacity(arr.len());
    for item in arr {
        if last_id.is_none() && arr.last().is_some_and(|last| std::ptr::eq(item, last)) {
            if let Some(id_s) = item.get("id").map(val_to_str).filter(|s| !s.is_empty()) {
                last_id = Some(id_s);
            }
        }
        let msg_id = item
            .get("global_msg_id")
            .or_else(|| item.get("globalMsgId"))
            .or_else(|| item.get("client_msg_id"))
            .or_else(|| item.get("id"))
            .map(val_to_str)
            .filter(|s| !s.is_empty() && s != "0")
            .unwrap_or_default();
        if msg_id.is_empty() {
            continue;
        }
        let cli_msg_id = item
            .get("client_msg_id")
            .or_else(|| item.get("clientMsgId"))
            .map(val_to_str)
            .unwrap_or_default();
        let owner_id = item
            .get("owner_id")
            .or_else(|| item.get("ownerId"))
            .map(val_to_str)
            .unwrap_or_default();
        let sender_name = item
            .get("owner_name")
            .or_else(|| item.get("ownerName"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let is_self = !self_uid.is_empty() && owner_id == self_uid;
        let raw_ts = item
            .get("created_time")
            .or_else(|| item.get("createdTime"))
            .and_then(val_to_i64)
            .unwrap_or(0);
        if raw_ts <= 0 {
            continue;
        }
        let timestamp_ms = normalize_ts_ms(raw_ts);

        let item_type = item
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let sub_type = item.get("subType").and_then(val_to_i64).unwrap_or(0);
        let src_url = first_valid_url(item, &["hd_url", "src_url", "url", "href"]);
        let thumb_raw = first_valid_url(item, &["thumb_url", "thumb", "normal_url"]);
        let thumb_url = if !thumb_raw.is_empty() {
            thumb_raw
        } else if item_type == "photo" || item_type == "image" || (item_type == "media" && sub_type != 2) {
            src_url.clone()
        } else {
            String::new()
        };
        let file_url = if !src_url.is_empty() {
            src_url
        } else {
            thumb_url.clone()
        };

        let (msg_type, content) = match item_type.as_str() {
            "file" => {
                let fname = item
                    .get("file_name")
                    .or_else(|| item.get("fileName"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Tệp đính kèm");
                let fsize = item
                    .get("file_size")
                    .or_else(|| item.get("fileSize"))
                    .and_then(val_to_i64)
                    .filter(|&v| v > 0)
                    .map(|v| format_file_size(v as u64))
                    .unwrap_or_default();
                let txt = if fsize.is_empty() {
                    format!("[File] {fname}")
                } else {
                    format!("[File] {fname} ({fsize})")
                };
                ("share.file".to_string(), txt)
            }
            "link" => {
                let title = item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let desc = item
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let formatted = format_link_card_storage(title, "", desc, &file_url);
                ("chat.recommended".to_string(), formatted)
            }
            "video" => ("chat.video.msg".to_string(), "[Video]".to_string()),
            "photo" | "image" => ("chat.photo".to_string(), "[Hình ảnh]".to_string()),
            "media" if sub_type == 2 => ("chat.video.msg".to_string(), "[Video]".to_string()),
            _ if !thumb_url.is_empty() => ("chat.photo".to_string(), "[Hình ảnh]".to_string()),
            _ => continue,
        };

        msgs.push(ChatMessage {
            msg_id,
            cli_msg_id,
            conv_id: conv_id.to_string(),
            sender_id: owner_id,
            sender_name,
            content,
            thumb_url,
            file_url,
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms,
            is_self,
            msg_type,
        });
    }

    (msgs, last_id, has_more)
}

async fn fetch_group_mediastore_preview(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
) -> Result<Vec<ChatMessage>, String> {
    let domain = session.domain_for("media_store", DEFAULT_MEDIA_STORE_DOMAIN);
    let clean_id = peer_id.trim_start_matches('g');
    let payload = json!({
        "limit": 50,
        "group_id": clean_id,
        "imei": session.imei
    });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/mediastore/preview");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("mediastore preview HTTP err: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("mediastore preview HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("mediastore preview read err: {e}"))?;
    let root: Value = serde_json::from_str(&body)
        .map_err(|e| format!("mediastore preview JSON err: {e}"))?;
    if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
        return Ok(Vec::new());
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };
    let (msgs, _, _) = parse_mediastore_page(&dec_val, conv_id, &session.uid);
    Ok(msgs)
}

async fn fetch_mediastore_list_pages(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    is_send2me: bool,
    max_pages: usize,
) -> Result<Vec<ChatMessage>, String> {
    let (domain, url, clean_id) = if is_send2me {
        let dom = session.domain_for("media_store_send2me", DEFAULT_MEDIA_STORE_SEND2ME_DOMAIN);
        (dom.clone(), format!("{dom}/api/media/oneone/list"), String::new())
    } else {
        let dom = session.domain_for("media_store", DEFAULT_MEDIA_STORE_DOMAIN);
        (
            dom.clone(),
            format!("{dom}/api/mediastore/list"),
            peer_id.trim_start_matches('g').to_string(),
        )
    };
    let _ = domain;
    let mut all = Vec::new();

    for media_type in ["media", "file", "link"] {
        let mut cursor_id: Option<String> = None;
        for _ in 0..max_pages {
            let mut payload = if is_send2me {
                json!({
                    "media_type": media_type,
                    "limit": 50
                })
            } else {
                json!({
                    "media_type": media_type,
                    "group_id": clean_id,
                    "imei": session.imei,
                    "limit": 50
                })
            };
            if let Some(lid) = &cursor_id {
                payload["last_id"] = json!(lid);
            }
            let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) else {
                break;
            };
            let Ok(resp) = http
                .get(&url)
                .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
                .query(&[
                    ("zpw_ver", API_VERSION.to_string()),
                    ("zpw_type", API_TYPE.to_string()),
                    ("params", enc),
                ])
                .send()
                .await
            else {
                break;
            };
            if !resp.status().is_success() {
                break;
            }
            let body = resp.text().await.unwrap_or_default();
            let Ok(root) = serde_json::from_str::<Value>(&body) else { break };
            if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
                break;
            }
            let dec_val = match root.get("data") {
                Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
                    Ok(dec) => serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null),
                    Err(_) => Value::Null,
                },
                Some(other) => other.clone(),
                None => Value::Null,
            };
            if let Some(inner_ec) = dec_val.get("error_code").and_then(val_to_i64) {
                if inner_ec != 0 {
                    break;
                }
            }
            let (msgs, next_last, has_more) = parse_mediastore_page(&dec_val, conv_id, &session.uid);
            let page_empty = msgs.is_empty();
            all.extend(msgs);
            if !has_more || page_empty {
                break;
            }
            if next_last.is_none() || next_last == cursor_id {
                break;
            }
            cursor_id = next_last;
        }
    }
    Ok(all)
}

async fn fetch_group_mediastore_list_all(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    max_pages: usize,
) -> Result<Vec<ChatMessage>, String> {
    fetch_mediastore_list_pages(http, session, conv_id, peer_id, false, max_pages).await
}

async fn fetch_send2me_mediastore_list_all(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    max_pages: usize,
) -> Result<Vec<ChatMessage>, String> {
    fetch_mediastore_list_pages(http, session, conv_id, peer_id, true, max_pages).await
}

async fn resolve_unknown_profiles(deps: &WorkerDeps, session: &SessionInfo, uids: Vec<String>) {
    let domain = session.domain_for("profile", DEFAULT_PROFILE_DOMAIN);
    let url = format!("{domain}/api/social/friend/getprofiles/v2?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");

    for chunk in uids.chunks(50) {
        let pver_map: Vec<String> = chunk.iter().map(|u| format!("{u}_0")).collect();
        let payload = json!({
            "phonebook_version": 0,
            "friend_pversion_map": pver_map,
            "avatar_size": 120,
            "language": "vi",
            "show_online_status": 1,
            "imei": session.imei
        });
        let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) else {
            continue;
        };
        let body_form = format!(
            "params={}",
            utf8_percent_encode(&enc, NON_ALPHANUMERIC)
        );
        let Ok(resp) = deps
            .http
            .post(&url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body_form)
            .send()
            .await
        else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let body = resp.text().await.unwrap_or_default();
        let Ok(root) = serde_json::from_str::<Value>(&body) else { continue };
        if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
            continue;
        }
        let dec_val = match root.get("data") {
            Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
                Ok(dec) => serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null),
                Err(_) => Value::Null,
            },
            Some(other) => other.clone(),
            None => Value::Null,
        };
        let payload_obj = dec_val.get("data").unwrap_or(&dec_val);
        let mut profs = Vec::new();
        for map_key in ["changed_profiles", "unchanged_profiles"] {
            if let Some(obj) = payload_obj.get(map_key).and_then(|v| v.as_object()) {
                for (uid, pval) in obj {
                    let name = pval
                        .get("displayName")
                        .or_else(|| pval.get("zaloName"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let avatar = pval
                        .get("avatar")
                        .and_then(|v| v.as_str())
                        .and_then(normalize_media_url)
                        .unwrap_or_default();
                    if name.is_empty() && avatar.is_empty() {
                        continue;
                    }
                    let clean_uid = canonical_conv_id(uid, false);
                    if clean_uid.is_empty() {
                        continue;
                    }
                    profs.push((clean_uid.clone(), name.clone(), avatar.clone()));
                    if let Ok(st) = deps.storage.lock() {
                        // Only update an existing 1-1 conversation (avoid spawning phantom 0-msg rows for group senders).
                        if st.get_conversation(&clean_uid).is_some() {
                            let _ = st.update_conversation_profile(
                                &clean_uid,
                                &clean_uid,
                                false,
                                &name,
                                &avatar,
                            );
                            if let Some(updated) = st.get_conversation(&clean_uid) {
                                deps.emit(AppEvent::ConversationUpdated(updated));
                            }
                        }
                    }
                    if !avatar.is_empty() {
                        spawn_image_fetch(deps, avatar, true);
                    }
                }
            }
        }
        if !profs.is_empty() {
            if let Ok(mut st) = deps.storage.lock() {
                let _ = st.upsert_user_profiles(&profs);
                st.backfill_missing_sender_names();
            }
        }
    }
}

async fn fetch_group_info_json(
    http: &reqwest::Client,
    session: &SessionInfo,
    raw_gid: &str,
) -> Result<Value, String> {
    let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
    let url = format!("{domain}/api/group/getgi/v2");
    let gid = raw_gid.trim_start_matches('g');
    if gid.is_empty() {
        return Err("Empty group id".to_string());
    }
    let payload = json!({
        "grid": gid,
        "avatar_size": 120,
        "member_avatar_size": 120,
        "mpage": 1,
        "mcount": 100,
        "imei": session.imei
    });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("getgi/v2 HTTP err: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("getgi/v2 HTTP {}", resp.status()));
    }
    let body = resp.text().await.unwrap_or_default();
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("getgi/v2 JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("getgi/v2 error_code={ec}"));
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };
    Ok(dec_val.get("data").unwrap_or(&dec_val).clone())
}

fn parse_group_members_response(g: &Value) -> (usize, Vec<GroupMemberItem>) {
    let creator_id = g.get("creatorId").map(val_to_str).unwrap_or_default();
    let mut admin_ids = HashSet::new();
    if let Some(arr) = g.get("adminIds").and_then(|v| v.as_array()) {
        for item in arr {
            let id = val_to_str(item);
            if !id.is_empty() {
                admin_ids.insert(id);
            }
        }
    }
    let mut members = Vec::new();
    if let Some(arr) = g.get("currentMems").and_then(|v| v.as_array()) {
        for m in arr {
            let uid = m.get("id").map(val_to_str).unwrap_or_default();
            if uid.is_empty() {
                continue;
            }
            let name = m
                .get("dName")
                .or_else(|| m.get("zaloName"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&uid)
                .to_string();
            let avatar_url = m
                .get("avatar")
                .or_else(|| m.get("avatar_25"))
                .and_then(|v| v.as_str())
                .and_then(normalize_media_url)
                .unwrap_or_default();
            let role = if !creator_id.is_empty() && uid == creator_id {
                "Trưởng nhóm".to_string()
            } else if admin_ids.contains(&uid) {
                "Phó nhóm".to_string()
            } else {
                "Thành viên".to_string()
            };
            members.push(GroupMemberItem {
                uid,
                name,
                avatar_url,
                role,
            });
        }
    }
    members.sort_by(|a, b| {
        let rank = |r: &str| match r {
            "Trưởng nhóm" => 0,
            "Phó nhóm" => 1,
            _ => 2,
        };
        rank(&a.role)
            .cmp(&rank(&b.role))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let total_members = g
        .get("totalMember")
        .and_then(val_to_i64)
        .filter(|&n| n > 0)
        .map(|n| n as usize)
        .unwrap_or(members.len());
    (total_members, members)
}

async fn fetch_group_detail_and_members(
    http: &reqwest::Client,
    session: &SessionInfo,
    raw_gid: &str,
) -> Result<(String, String, Vec<(String, String, String)>), String> {
    let g = fetch_group_info_json(http, session, raw_gid).await?;
    let name = g
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let avatar = g
        .get("avt")
        .or_else(|| g.get("fullAvt"))
        .and_then(|v| v.as_str())
        .and_then(normalize_media_url)
        .unwrap_or_default();

    let (_, detailed) = parse_group_members_response(&g);
    let members = detailed
        .into_iter()
        .map(|m| (m.uid, m.name, m.avatar_url))
        .collect();
    Ok((name, avatar, members))
}

async fn resolve_unknown_groups(deps: &WorkerDeps, session: &SessionInfo, gids: Vec<String>) {
    let sem = Arc::new(Semaphore::new(4));
    let (rtx, mut rrx) = mpsc::unbounded_channel::<(String, String, String, Vec<(String, String, String)>)>();

    for raw_gid in gids.into_iter().take(25) {
        let gid = raw_gid.trim_start_matches('g').to_string();
        if gid.is_empty() {
            continue;
        }
        let sem = sem.clone();
        let http = deps.http.clone();
        let sess = session.clone();
        let rtx = rtx.clone();
        tokio::spawn(async move {
            let _permit = sem.acquire_owned().await;
            if let Ok((name, avatar, members)) = fetch_group_detail_and_members(&http, &sess, &gid).await {
                let _ = rtx.send((gid, name, avatar, members));
            }
        });
    }
    drop(rtx);

    while let Some((gid, name, avatar, members)) = rrx.recv().await {
        let conv_id = format!("g{gid}");
        if !name.is_empty() || !avatar.is_empty() {
            deps.log(format!("[SYNC] Resolved group {conv_id} -> '{name}' ({} mems)", members.len()));
            if let Ok(st) = deps.storage.lock() {
                let _ = st.update_conversation_profile(&conv_id, &gid, true, &name, &avatar);
                if let Some(updated) = st.get_conversation(&conv_id) {
                    deps.emit(AppEvent::ConversationUpdated(updated));
                }
            }
            if !avatar.is_empty() {
                spawn_image_fetch(deps, avatar, true);
            }
        }
        if !members.is_empty() {
            if let Ok(mut st) = deps.storage.lock() {
                let _ = st.upsert_user_profiles(&members);
                if st.backfill_missing_sender_names() > 0 {
                    if let Ok(msgs) = st.load_messages(&conv_id, 500) {
                        deps.emit(AppEvent::MessagesLoaded {
                            conv_id,
                            messages: msgs,
                        });
                    }
                }
            }
        }
    }
}

fn parse_sticker_item_json(obj: &Value) -> Option<StickerItem> {
    let id = obj.get("id").and_then(val_to_i64).filter(|&v| v > 0)?;
    let cate_id = obj
        .get("cateId")
        .or_else(|| obj.get("catId"))
        .and_then(val_to_i64)
        .unwrap_or(0);
    let stype = obj.get("type").and_then(val_to_i64).unwrap_or(7) as i32;
    let total_frames = obj
        .get("totalFrames")
        .and_then(val_to_i64)
        .unwrap_or(1)
        .clamp(1, 64) as u32;
    let duration_ms = obj
        .get("duration")
        .and_then(val_to_i64)
        .unwrap_or(300)
        .clamp(50, 5000) as u32;
    let preview_url = obj
        .get("stickerUrl")
        .and_then(|v| v.as_str())
        .and_then(normalize_media_url)
        .unwrap_or_else(|| format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id}&size=130"));
    let sprite_url = obj
        .get("stickerSpriteUrl")
        .and_then(|v| v.as_str())
        .and_then(normalize_media_url)
        .unwrap_or_default();
    Some(StickerItem {
        id,
        cate_id,
        stype,
        preview_url,
        sprite_url,
        total_frames,
        duration_ms,
    })
}

fn sticker_display_url(item: &StickerItem) -> String {
    if item.total_frames > 1 && !item.sprite_url.is_empty() {
        format!(
            "{}#frames={}&dur={}",
            item.sprite_url, item.total_frames, item.duration_ms
        )
    } else {
        item.preview_url.clone()
    }
}

fn extract_sticker_id_from_url(url: &str) -> Option<i64> {
    let idx = url.find("eid=")?;
    let rest = &url[idx + 4..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<i64>().ok().filter(|&v| v > 0)
}

async fn resolve_stickers_detail(
    ctx: &mut WorkerCtx,
    session: &SessionInfo,
    stickers: Vec<(String, String, i64)>,
) {
    let domain = session.domain_for("sticker", DEFAULT_STICKER_DOMAIN);
    let url = format!("{domain}/api/message/sticker/sticker_detail");

    let mut seen = HashSet::new();
    for (conv_id, msg_id, sid) in stickers {
        if conv_id.trim().is_empty() || msg_id.trim().is_empty() || sid <= 0 || !seen.insert((conv_id.clone(), msg_id.clone(), sid)) {
            continue;
        }
        let item = if let Some(cached) = ctx.sticker_cache.get(&sid) {
            cached.clone()
        } else {
            let Ok(enc) = session_encode_aes(&session.zpw_enk, &json!({ "sid": sid }).to_string()) else {
                continue;
            };
            let Ok(resp) = ctx
                .http
                .get(&url)
                .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
                .query(&[
                    ("zpw_ver", API_VERSION.to_string()),
                    ("zpw_type", API_TYPE.to_string()),
                    ("params", enc),
                ])
                .send()
                .await
            else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let body = resp.text().await.unwrap_or_default();
            let Ok(root) = serde_json::from_str::<Value>(&body) else { continue };
            if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
                continue;
            }
            let dec_val = match root.get("data") {
                Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
                    Ok(dec) => serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null),
                    Err(_) => Value::Null,
                },
                Some(other) => other.clone(),
                None => Value::Null,
            };
            let d = dec_val.get("data").unwrap_or(&dec_val);
            let Some(parsed) = parse_sticker_item_json(d) else { continue };
            ctx.sticker_cache.insert(sid, parsed.clone());
            parsed
        };

        let resolved_url = sticker_display_url(&item);
        if let Ok(st) = ctx.storage.lock() {
            if let Some(updated) = st.update_message_thumb(&conv_id, &msg_id, &resolved_url) {
                ctx.emit(AppEvent::MessageUpdated(updated));
            }
        }
        spawn_image_fetch(&ctx.deps(), resolved_url, false);
    }
}

async fn handle_load_sticker_pack(ctx: &mut WorkerCtx, session: &SessionInfo, cate_id: i64) {
    let domain = session.domain_for("sticker", DEFAULT_STICKER_DOMAIN);
    let url = format!("{domain}/api/message/sticker/category/sticker_detail");
    let payload = json!({ "cid": cate_id.to_string() });
    let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) else {
        return;
    };
    let resp = match ctx
        .http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            ctx.log(format!("[STICKER] Pack {cate_id} HTTP err: {e}"));
            ctx.emit(AppEvent::StickerPackLoaded {
                cate_id,
                items: Vec::new(),
            });
            return;
        }
    };
    if !resp.status().is_success() {
        let st = resp.status();
        ctx.log(format!("[STICKER] Pack {cate_id} HTTP {st}"));
        ctx.emit(AppEvent::StickerPackLoaded {
            cate_id,
            items: Vec::new(),
        });
        return;
    }
    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            ctx.log(format!("[STICKER] Pack {cate_id} JSON err: {e}"));
            ctx.emit(AppEvent::StickerPackLoaded {
                cate_id,
                items: Vec::new(),
            });
            return;
        }
    };
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        ctx.log(format!("[STICKER] Pack {cate_id} error_code={ec}"));
        ctx.emit(AppEvent::StickerPackLoaded {
            cate_id,
            items: Vec::new(),
        });
        return;
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
            Ok(dec) => serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null),
            Err(_) => Value::Null,
        },
        Some(other) => other.clone(),
        None => Value::Null,
    };
    let arr_opt = dec_val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| dec_val.as_array());
    let mut items = Vec::new();
    if let Some(arr) = arr_opt {
        for entry in arr {
            if let Some(item) = parse_sticker_item_json(entry) {
                ctx.sticker_cache.insert(item.id, item.clone());
                items.push(item);
            }
        }
    }
    ctx.log(format!("[STICKER] Loaded {} stickers for pack {cate_id}", items.len()));
    ctx.emit(AppEvent::StickerPackLoaded { cate_id, items });
}

async fn fetch_friends(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<Vec<Conversation>, String> {
    let domain = session.domain_for("profile", DEFAULT_PROFILE_DOMAIN);
    let payload = json!({
        "incInvalid": 1,
        "page": 1,
        "count": 20000,
        "avatar_size": 120,
        "actiontime": 0,
        "imei": session.imei
    });
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/social/friend/getfriends");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
        .map_err(|e| format!("HTTP err: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Friends HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("Read err: {e}"))?;
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).map_err(|e| format!("Decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };

    let arr = dec_val
        .as_array()
        .or_else(|| dec_val.get("data").and_then(|d| d.as_array()))
        .cloned()
        .unwrap_or_default();

    let mut convs = Vec::with_capacity(arr.len());
    for item in arr {
        let uid = item.get("userId").map(val_to_str).unwrap_or_default();
        if uid.is_empty() {
            continue;
        }
        let name = item
            .get("displayName")
            .or_else(|| item.get("zaloName"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&uid)
            .to_string();
        let last_ts = 0;
        let avatar_url = item
            .get("avatar")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        convs.push(Conversation {
            id: uid.clone(),
            peer_id: uid,
            name,
            is_group: false,
            is_pinned: false,
            last_message: String::new(),
            last_ts,
            unread_count: 0,
            avatar_url,
        });
    }
    Ok(convs)
}

async fn fetch_groups(
    http: &reqwest::Client,
    session: &SessionInfo,
) -> Result<Vec<Conversation>, String> {
    let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
    let url = format!("{domain}/api/group/getlg/v4?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .send()
        .await
        .map_err(|e| format!("HTTP err: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Groups HTTP {}", resp.status()));
    }
    let body = resp.text().await.map_err(|e| format!("Read err: {e}"))?;
    let root: Value = serde_json::from_str(&body).map_err(|e| format!("JSON err: {e}"))?;
    if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
        return Err(format!("getlg/v4 error: {body}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec).map_err(|e| format!("Decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };

    let grid_map = dec_val
        .get("gridVerMap")
        .or_else(|| dec_val.get("data").and_then(|d| d.get("gridVerMap")))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();

    if grid_map.is_empty() {
        return Ok(Vec::new());
    }

    let keys: Vec<(String, Value)> = grid_map.into_iter().collect();
    let mut convs = Vec::new();
    for chunk in keys.chunks(50) {
        let mut sub_map = serde_json::Map::new();
        for (k, _v) in chunk {
            sub_map.insert(k.clone(), json!(0));
        }
        let inner = json!({
            "gridVerMap": Value::Object(sub_map).to_string()
        });
        let enc = session_encode_aes(&session.zpw_enk, &inner.to_string())?;
        let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();
        let mg_url =
            format!("{domain}/api/group/getmg-v2?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");

        let resp2 = http
            .post(&mg_url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(format!("params={enc_q}"))
            .send()
            .await
            .map_err(|e| format!("getmg-v2 HTTP err: {e}"))?;
        if !resp2.status().is_success() {
            continue;
        }
        let body2 = resp2.text().await.map_err(|e| format!("getmg read err: {e}"))?;
        let root2: Value =
            serde_json::from_str(&body2).map_err(|e| format!("getmg JSON err: {e}"))?;
        if root2.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
            continue;
        }
        let info_val = match root2.get("data") {
            Some(Value::String(s)) => {
                let dec = session_decode_aes(&session.zpw_enk, s)?;
                serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
            }
            Some(other) => other.clone(),
            None => Value::Null,
        };
        if let Some(map_obj) = info_val
            .get("gridInfoMap")
            .or_else(|| info_val.get("data").and_then(|d| d.get("gridInfoMap")))
            .and_then(|v| v.as_object())
        {
            for (gid, gval) in map_obj {
                let name = gval
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(gid)
                    .to_string();
                let avatar_url = gval
                    .get("avt")
                    .or_else(|| gval.get("fullAvt"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let ts = 0;
                convs.push(Conversation {
                    id: format!("g{gid}"),
                    peer_id: gid.clone(),
                    name,
                    is_group: true,
                    is_pinned: false,
                    last_message: String::new(),
                    last_ts: ts,
                    unread_count: 0,
                    avatar_url,
                });
            }
        }
    }

    Ok(convs)
}

async fn post_form_encrypted(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    payload: &Value,
) -> Result<Value, String> {
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let body_form = format!(
        "params={}",
        utf8_percent_encode(&enc, NON_ALPHANUMERIC)
    );
    let resp = http
        .post(url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body_form)
        .send()
        .await
        .map_err(|e| format!("Network err: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("HTTP {status}: {body}"));
    }
    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid JSON ({e}): {body}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let emsg = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("API error");
        return Err(format!("error_code={ec}: {emsg}"));
    }
    if let Some(Value::String(s)) = root.get("data") {
        if let Ok(dec) = session_decode_aes(&session.zpw_enk, s) {
            if let Ok(v) = serde_json::from_str::<Value>(&dec) {
                return Ok(v);
            }
        }
    }
    Ok(root.get("data").cloned().unwrap_or(Value::Null))
}

async fn post_form_encrypted_checked(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    payload: &Value,
) -> Result<Value, String> {
    let dec = post_form_encrypted(http, session, url, payload).await?;
    if let Some(ec) = dec.get("error_code").and_then(val_to_i64) {
        if ec != 0 {
            let em = dec
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("API error");
            return Err(format!("inner error_code={ec}: {em}"));
        }
    }
    Ok(dec)
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_location(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    lat: f64,
    lon: f64,
    label: String,
) {
    if !crate::map_view::is_valid_lat_lon(lat, lon) {
        deps.emit(AppEvent::SendFailed {
            conv_id,
            error: "Tọa độ vị trí không hợp lệ.".to_string(),
        });
        return;
    }
    let client_id = now_ms();
    let href = crate::map_view::google_maps_url(lat, lon);
    let display_label = if label.trim().is_empty() {
        format!("{lat:.5}, {lon:.5}")
    } else {
        label.trim().to_string()
    };
    let title = format!("[Vị trí] {display_label}");
    let desc = format!("Tọa độ: {lat:.6}, {lon:.6}");
    let (link_url, link_payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        let grid = peer_id.trim_start_matches('g');
        (
            format!("{domain}/api/group/sendlink?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "grid": grid,
                "msg": title,
                "href": href,
                "src": "maps.google.com",
                "title": title,
                "desc": desc,
                "language": "vi",
                "thumb": "",
                "type": 0,
                "media": "",
                "clientId": client_id,
                "mentionInfo": "[]",
                "imei": session.imei,
                "visibility": 0
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/link?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "toId": peer_id,
                "msg": title,
                "href": href,
                "src": "maps.google.com",
                "title": title,
                "desc": desc,
                "language": "vi",
                "thumb": "",
                "type": 0,
                "media": "",
                "clientId": client_id,
                "mentionInfo": "",
                "imei": session.imei
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &link_url, &link_payload).await {
        Ok(dec) => {
            let id_candidate = dec
                .get("msgId")
                .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                .map(val_to_str)
                .unwrap_or_default();
            let msg_id = if id_candidate.is_empty() {
                format!("local-loc-{client_id}")
            } else {
                id_candidate
            };
            let msg = ChatMessage {
                msg_id,
                cli_msg_id: client_id.to_string(),
                conv_id: conv_id.clone(),
                sender_id: session.uid.clone(),
                sender_name: session.display_name.clone(),
                content: title.clone(),
                thumb_url: String::new(),
                file_url: href,
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: client_id,
                is_self: true,
                msg_type: "chat.location.new".to_string(),
            };
            if let Ok(st) = deps.storage.lock() {
                let _ = st.insert_message(&msg);
                let _ = st.update_conversation_preview(
                    &conv_id,
                    &peer_id,
                    &peer_id,
                    is_group,
                    &title,
                    client_id,
                    0,
                );
            }
            deps.log(format!("[MAP] Sent location '{display_label}' to {conv_id}"));
            deps.emit(AppEvent::MessageSent(msg));
            deps.emit(AppEvent::ToastNotice {
                message: format!("Đã gửi vị trí: {display_label}"),
                is_error: false,
            });
        }
        Err(error) => {
            deps.log(format!("[MAP] Send location failed ({conv_id}): {error}"));
            deps.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

async fn handle_send_message(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    text: String,
) {
    let client_id = now_ms();
    if let Some(href) = crate::win_emoji::extract_first_http_url(&text) {
        let (host, meta_title, meta_desc, meta_thumb) = fetch_link_preview_meta(&href).await;
        let send_desc = if meta_desc.is_empty() {
            meta_title.as_str()
        } else {
            meta_desc.as_str()
        };
        let send_title = if !meta_title.is_empty() && text.trim() == href {
            meta_title.as_str()
        } else {
            text.as_str()
        };
        let (link_url, link_payload) = if is_group {
            let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
            (
                format!("{domain}/api/group/sendlink?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
                json!({
                    "grid": peer_id,
                    "msg": text,
                    "href": href,
                    "src": host,
                    "title": send_title,
                    "desc": send_desc,
                    "language": "vi",
                    "thumb": meta_thumb,
                    "type": 0,
                    "media": "",
                    "clientId": client_id,
                    "mentionInfo": "[]",
                    "imei": session.imei,
                    "visibility": 0
                }),
            )
        } else {
            let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
            (
                format!("{domain}/api/message/link?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
                json!({
                    "toId": peer_id,
                    "msg": text,
                    "href": href,
                    "src": host,
                    "title": send_title,
                    "desc": send_desc,
                    "language": "vi",
                    "thumb": meta_thumb,
                    "type": 0,
                    "media": "",
                    "clientId": client_id,
                    "mentionInfo": "",
                    "imei": session.imei
                }),
            )
        };

        match post_form_encrypted(&deps.http, &session, &link_url, &link_payload).await {
            Ok(dec) => {
                let id_candidate = dec
                    .get("msgId")
                    .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                    .map(val_to_str)
                    .unwrap_or_default();
                let msg_id = if id_candidate.is_empty() {
                    format!("local-{client_id}")
                } else {
                    id_candidate
                };
                let content = format_link_card_storage(&text, &meta_title, &meta_desc, &href);
                let preview = format_link_sidebar_preview(&content, &href);
                let msg = ChatMessage {
                    msg_id,
                    cli_msg_id: client_id.to_string(),
                    conv_id: conv_id.clone(),
                    sender_id: session.uid.clone(),
                    sender_name: session.display_name.clone(),
                    content,
                    thumb_url: meta_thumb,
                    file_url: href,
                    quote_preview: String::new(),
                    reactions: String::new(),
                    timestamp_ms: client_id,
                    is_self: true,
                    msg_type: "chat.recommended".to_string(),
                };
                if let Ok(st) = deps.storage.lock() {
                    let _ = st.insert_message(&msg);
                    let _ = st.update_conversation_preview(
                        &conv_id,
                        &peer_id,
                        &peer_id,
                        is_group,
                        &preview,
                        client_id,
                        0,
                    );
                }
                deps.log(format!("[LINK] Sent link to {conv_id} (msg_id={})", msg.msg_id));
                deps.emit(AppEvent::MessageSent(msg));
                return;
            }
            Err(e) => {
                deps.log(format!("[LINK] sendlink failed ({e}), falling back to text SMS"));
            }
        }
    }

    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/sendmsg?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "message": text,
                "clientId": client_id,
                "imei": session.imei,
                "grid": peer_id,
                "visibility": 0
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/sms?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "message": text,
                "clientId": client_id,
                "imei": session.imei,
                "toid": peer_id
            }),
        )
    };

    match post_form_encrypted(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            let id_candidate = dec
                .get("msgId")
                .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                .map(val_to_str)
                .unwrap_or_default();
            let msg_id = if id_candidate.is_empty() {
                format!("local-{client_id}")
            } else {
                id_candidate
            };
            let msg = ChatMessage {
                msg_id,
                cli_msg_id: client_id.to_string(),
                conv_id: conv_id.clone(),
                sender_id: session.uid.clone(),
                sender_name: session.display_name.clone(),
                content: text.clone(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: client_id,
                is_self: true,
                msg_type: "webchat".to_string(),
            };
            if let Ok(st) = deps.storage.lock() {
                let _ = st.insert_message(&msg);
                let _ = st.update_conversation_preview(
                    &conv_id,
                    &peer_id,
                    &peer_id,
                    is_group,
                    &text,
                    client_id,
                    0,
                );
            }
            deps.log(format!("[MSG] Sent text to {conv_id} (msg_id={})", msg.msg_id));
            deps.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            deps.log(format!("[MSG] Send failed: {error}"));
            deps.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_photo(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    filename: String,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    caption: String,
) {
    let client_id = now_ms();
    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let (path, msg_type_num, payload) = if is_group {
        (
            "/api/group/sendpt",
            11,
            json!({
                "clientId": client_id,
                "desc": caption,
                "width": width.max(1),
                "height": height.max(1),
                "grid": peer_id,
                "visibility": 0
            }),
        )
    } else {
        (
            "/api/message/photo",
            2,
            json!({
                "clientId": client_id,
                "desc": caption,
                "width": width.max(1),
                "height": height.max(1),
                "toid": peer_id
            }),
        )
    };

    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(s) => s,
        Err(error) => {
            deps.emit(AppEvent::SendFailed { conv_id, error });
            return;
        }
    };
    let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{domain}{path}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}&params={enc_q}&type={msg_type_num}"
    );

    let mime = mime_for_filename(&filename);
    let (content_type_hdr, body_bytes) =
        build_multipart_file_body("fileContent", &filename, mime, &bytes);

    let resp = match deps
        .http
        .post(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .header(reqwest::header::CONTENT_TYPE, content_type_hdr)
        .body(body_bytes)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            deps.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("Photo upload HTTP err: {e}"),
            });
            return;
        }
    };

    if !resp.status().is_success() {
        let status = resp.status();
        let body_err = resp.text().await.unwrap_or_default();
        deps.emit(AppEvent::SendFailed {
            conv_id,
            error: format!("Photo upload HTTP {status}: {body_err}"),
        });
        return;
    }
    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            deps.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("Photo resp JSON err ({e}): {body}"),
            });
            return;
        }
    };
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("Upload failed");
        deps.emit(AppEvent::SendFailed {
            conv_id,
            error: format!("Photo upload error_code={ec}: {em}"),
        });
        return;
    }

    let dec = decode_inner_envelope(&session, &root);
    let d = dec.get("data").unwrap_or(&dec);
    let msg_id = d
        .get("msgId")
        .or_else(|| d.get("photoId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-photo-{client_id}"));
    let thumb_url = first_valid_url(d, &["thumbUrl", "thumb", "normalUrl"]);
    let mut file_url = first_valid_url(d, &["normalUrl", "hdUrl", "finishedUrl"]);
    if file_url.is_empty() {
        file_url = thumb_url.clone();
    }

    // Also render instant local preview even if server doesn't return thumbUrl immediately.
    let preview_key = if !thumb_url.is_empty() {
        thumb_url.clone()
    } else {
        format!("local://photo/{msg_id}")
    };
    let preview_bytes = bytes;
    if let Ok(Ok((pw, ph, rgba))) = tokio::task::spawn_blocking(move || {
        image::load_from_memory(&preview_bytes).map(|dyn_img| resize_media_rgba(dyn_img, 260))
    })
    .await
    {
        deps.emit(AppEvent::ImageReady {
            url: preview_key.clone(),
            width: pw,
            height: ph,
            rgba,
            is_avatar: false,
        });
    }

    let content = if caption.trim().is_empty() {
        format!("[Hình ảnh] {filename}")
    } else {
        format!("[Hình ảnh] {}", caption.trim())
    };
    let msg = ChatMessage {
        msg_id,
        cli_msg_id: client_id.to_string(),
        conv_id: conv_id.clone(),
        sender_id: session.uid.clone(),
        sender_name: session.display_name.clone(),
        content: content.clone(),
        thumb_url: preview_key,
        file_url,
        quote_preview: String::new(),
        reactions: String::new(),
        timestamp_ms: client_id,
        is_self: true,
        msg_type: "chat.photo".to_string(),
    };

    if let Ok(st) = deps.storage.lock() {
        let _ = st.insert_message(&msg);
        let _ = st.update_conversation_preview(
            &conv_id,
            &peer_id,
            &peer_id,
            is_group,
            &content,
            client_id,
            0,
        );
    }
    deps.log(format!("[MEDIA] Photo sent to {conv_id} (msg_id={})", msg.msg_id));
    deps.emit(AppEvent::MessageSent(msg));
}

const ASYNC_FILE_CHUNK_SIZE: usize = 256_000;
const ASYNC_FILE_MAX_BYTES: u64 = 100 * 1024 * 1024;

struct ParsedAsyncChunkResp {
    is_duplicate: bool,
    #[allow(dead_code)]
    finished: bool,
    file_id_val: Option<Value>,
    file_id_str: String,
    url: String,
}

fn zalo_file_extension(filename: &str) -> String {
    let Some(dot_idx) = filename.rfind('.') else {
        return String::new();
    };
    let ext = &filename[dot_idx + 1..];
    if ext.chars().count() >= 7 {
        String::new()
    } else {
        ext.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn build_asyncfile_upload_params(
    peer_id: &str,
    is_group: bool,
    filename: &str,
    client_id: i64,
    total_size: u64,
    total_chunk: usize,
    chunk_id: usize,
    imei: &str,
) -> Value {
    let mut obj = json!({
        "totalChunk": total_chunk,
        "fileName": filename,
        "clientId": client_id,
        "totalSize": total_size,
        "imei": imei,
        "chunkId": chunk_id,
    });
    if let Some(map) = obj.as_object_mut() {
        if is_group {
            map.insert(
                "grid".to_string(),
                Value::String(peer_id.trim_start_matches('g').to_string()),
            );
        } else {
            map.insert("toid".to_string(), Value::String(peer_id.to_string()));
        }
    }
    obj
}

#[allow(clippy::too_many_arguments)]
fn build_asyncfile_msg_params(
    peer_id: &str,
    is_group: bool,
    file_id_val: &Value,
    file_url: &str,
    checksum: &str,
    filename: &str,
    total_size: u64,
    client_id: i64,
    imei: &str,
) -> Value {
    let ext = zalo_file_extension(filename);
    let mut obj = json!({
        "fileId": file_id_val,
        "fileUrl": file_url,
        "checksum": checksum,
        "checksumSha": "",
        "extension": ext,
        "totalSize": total_size,
        "fileName": filename,
        "clientId": client_id,
        "fType": 1,
        "ttl": 0,
        "zsource": -1,
    });
    if let Some(map) = obj.as_object_mut() {
        if is_group {
            map.insert(
                "grid".to_string(),
                Value::String(peer_id.trim_start_matches('g').to_string()),
            );
        } else {
            map.insert("toid".to_string(), Value::String(peer_id.to_string()));
            map.insert("imei".to_string(), Value::String(imei.to_string()));
        }
    }
    obj
}

fn parse_asyncfile_chunk_response(
    session: &SessionInfo,
    body: &str,
) -> Result<ParsedAsyncChunkResp, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("Phản hồi tải chunk không phải JSON ({e}): {body}"))?;
    let outer_ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if outer_ec != 0 {
        let em = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Upload failed");
        return Err(format!("Tải chunk thất bại error_code={outer_ec}: {em}"));
    }

    let inner = decode_inner_envelope(session, &root);
    if inner.is_null() {
        return Err("Giải mã dữ liệu phản hồi tải chunk thất bại.".to_string());
    }
    let inner_ec = inner.get("error_code").and_then(val_to_i64);
    if let Some(ec) = inner_ec {
        if ec != 0 && ec != 1 {
            let em = inner
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Chunk upload failed");
            return Err(format!("Tải chunk thất bại (inner error_code={ec}): {em}"));
        }
    } else if inner.get("data").is_none()
        && inner.get("fileId").is_none()
        && inner.get("clientFileId").is_none()
    {
        return Err("Phản hồi tải chunk thiếu error_code nội bộ.".to_string());
    }

    let d = inner.get("data").filter(|v| !v.is_null()).unwrap_or(&inner);
    let finished = d
        .get("finished")
        .or_else(|| d.get("isFinish"))
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::String(s) => s == "1" || s.eq_ignore_ascii_case("true"),
            _ => false,
        })
        .unwrap_or(false);
    let file_id_val = d
        .get("fileId")
        .or_else(|| d.get("clientFileId"))
        .filter(|v| !v.is_null())
        .cloned();
    let file_id_str = file_id_val
        .as_ref()
        .map(val_to_str)
        .filter(|s| !s.is_empty() && s != "0")
        .unwrap_or_default();
    let url = first_valid_url(d, &["url", "fileUrl"]);

    Ok(ParsedAsyncChunkResp {
        is_duplicate: inner_ec == Some(1),
        finished,
        file_id_val,
        file_id_str,
        url,
    })
}

fn extract_file_done_event(
    ctrl_item: &Value,
    content_val: &Value,
    data_obj: &Value,
) -> Option<(String, String)> {
    let act_type = content_val
        .get("act_type")
        .or_else(|| ctrl_item.get("act_type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if act_type != "file_done" {
        return None;
    }
    let file_id = content_val
        .get("fileId")
        .or_else(|| data_obj.get("fileId"))
        .or_else(|| ctrl_item.get("fileId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty() && s != "0")?;
    let url = {
        let primary = first_valid_url(data_obj, &["url", "fileUrl"]);
        if primary.is_empty() {
            first_valid_url(content_val, &["url", "fileUrl"])
        } else {
            primary
        }
    };
    if url.is_empty() {
        return None;
    }
    Some((file_id, url))
}

fn safe_url_diag_str(raw: &str) -> String {
    url::Url::parse(raw)
        .map(|u| safe_url_diag(&u))
        .unwrap_or_else(|_| "<invalid-url>".to_string())
}

async fn post_asyncfile_chunk(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    filename: &str,
    chunk: &[u8],
) -> Result<ParsedAsyncChunkResp, String> {
    let (content_type_hdr, body_bytes) =
        build_multipart_file_body("chunkContent", filename, "application/octet-stream", chunk);
    let resp = http
        .post(url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .header(reqwest::header::CONTENT_TYPE, content_type_hdr)
        .body(body_bytes)
        .send()
        .await
        .map_err(|e| format!("Lỗi mạng khi tải tệp: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("Tải tệp HTTP {status}: {body}"));
    }
    parse_asyncfile_chunk_response(session, &body)
}

async fn handle_send_file(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    path: PathBuf,
) {
    let fail = |error: String| {
        deps.log(format!("[FILE] Send failed ({conv_id}): {error}"));
        deps.emit(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit(AppEvent::SendFailed {
            conv_id: conv_id.clone(),
            error,
        });
    };

    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "file.bin".to_string());

    let read_res = tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|e| format!("Không đọc được tệp: {e}"))?;
        if !meta.is_file() {
            return Err("Đường dẫn được chọn không phải tệp hợp lệ.".to_string());
        }
        if meta.len() == 0 {
            return Err("Không thể gửi tệp rỗng (0 byte).".to_string());
        }
        if meta.len() > ASYNC_FILE_MAX_BYTES {
            return Err("Tệp vượt giới hạn 100 MB của asyncfile.".to_string());
        }
        let bytes = std::fs::read(&path).map_err(|e| format!("Không đọc được tệp: {e}"))?;
        if bytes.is_empty() {
            return Err("Không thể gửi tệp rỗng (0 byte).".to_string());
        }
        let checksum = hex::encode(Md5::digest(&bytes));
        Ok::<(Vec<u8>, String), String>((bytes, checksum))
    })
    .await
    .unwrap_or_else(|e| Err(format!("Lỗi tác vụ đọc tệp: {e}")));

    let (bytes, checksum) = match read_res {
        Ok(res) => res,
        Err(err) => {
            fail(err);
            return;
        }
    };
    handle_send_file_bytes(deps, session, conv_id, peer_id, is_group, filename, bytes, checksum)
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_file_bytes(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    filename: String,
    bytes: Vec<u8>,
    checksum: String,
) {
    let fail = |error: String| {
        deps.log(format!("[FILE] Send failed ({conv_id}): {error}"));
        deps.emit(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit(AppEvent::SendFailed {
            conv_id: conv_id.clone(),
            error,
        });
    };

    if bytes.is_empty() {
        fail("Không thể gửi tệp rỗng (0 byte).".to_string());
        return;
    }
    if bytes.len() as u64 > ASYNC_FILE_MAX_BYTES {
        fail("Tệp vượt giới hạn 100 MB của asyncfile.".to_string());
        return;
    }

    let total_size = bytes.len() as u64;
    let total_chunk = bytes.len().div_ceil(ASYNC_FILE_CHUNK_SIZE).max(1);
    let client_id = now_ms();
    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let (upload_ep, msg_ep, msg_type_num) = if is_group {
        ("/api/group/asyncfile/upload", "/api/group/asyncfile/msg", 11u8)
    } else {
        ("/api/message/asyncfile/upload", "/api/message/asyncfile/msg", 2u8)
    };

    deps.log(format!(
        "[FILE] Uploading '{filename}' ({total_size} bytes, {total_chunk} chunk(s)) to {conv_id}"
    ));
    deps.emit(AppEvent::UploadStatus {
        conv_id: conv_id.clone(),
        message: Some(format!("Đang tải tệp '{filename}'...")),
    });

    let mut final_url = String::new();
    let mut final_file_id_val: Option<Value> = None;
    let mut final_file_id_str = String::new();
    let mut last_chunk_url = String::new();
    let mut last_chunk_range: (usize, usize) = (0, bytes.len());

    for chunk_id in 1..=total_chunk {
        if total_chunk > 1 && (chunk_id == 1 || chunk_id % 4 == 0 || chunk_id == total_chunk) {
            deps.emit(AppEvent::UploadStatus {
                conv_id: conv_id.clone(),
                message: Some(format!("Đang tải '{filename}' ({chunk_id}/{total_chunk})...")),
            });
        }
        let start = (chunk_id - 1) * ASYNC_FILE_CHUNK_SIZE;
        let end = (start + ASYNC_FILE_CHUNK_SIZE).min(bytes.len());
        let upload_params = build_asyncfile_upload_params(
            &peer_id,
            is_group,
            &filename,
            client_id,
            total_size,
            total_chunk,
            chunk_id,
            &session.imei,
        );
        let enc = match session_encode_aes(&session.zpw_enk, &upload_params.to_string()) {
            Ok(s) => s,
            Err(err) => {
                fail(err);
                return;
            }
        };
        let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();
        let chunk_url = format!(
            "{domain}{upload_ep}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}&params={enc_q}&type={msg_type_num}"
        );
        last_chunk_url = chunk_url.clone();
        last_chunk_range = (start, end);

        let parsed = match post_asyncfile_chunk(
            &deps.http,
            &session,
            &chunk_url,
            &filename,
            &bytes[start..end],
        )
        .await
        {
            Ok(p) => p,
            Err(err) => {
                fail(format!("Chunk {chunk_id}/{total_chunk}: {err}"));
                return;
            }
        };

        if let Some(fid) = parsed.file_id_val {
            final_file_id_val = Some(fid);
        }
        if !parsed.file_id_str.is_empty() {
            final_file_id_str = parsed.file_id_str;
        }
        if !parsed.url.is_empty() {
            final_url = parsed.url;
        }
        if parsed.is_duplicate && !final_file_id_str.is_empty() {
            deps.log(format!(
                "[FILE] Duplicate shortcut on chunk {chunk_id}/{total_chunk} for fileId={final_file_id_str}"
            ));
            break;
        }
    }

    let Some(file_id_val) = final_file_id_val.filter(|_| !final_file_id_str.is_empty()) else {
        fail("Máy chủ không trả về fileId sau khi tải đủ các phần tệp.".to_string());
        return;
    };

    if final_url.is_empty() {
        deps.emit(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: Some("Đang chờ máy chủ hoàn tất xử lý tệp...".to_string()),
        });
        match deps.async_files.subscribe(&final_file_id_str) {
            Ok(url) => {
                final_url = url;
            }
            Err(mut rx) => {
                let schedule = [8u64, 12, 15, 10];
                for (attempt_idx, wait_secs) in schedule.iter().enumerate() {
                    let received_url = tokio::select! {
                        res = &mut rx => res.ok(),
                        _ = tokio::time::sleep(Duration::from_secs(*wait_secs)) => None,
                    };
                    if let Some(url) = received_url.filter(|s| !s.is_empty()) {
                        final_url = url;
                        break;
                    }
                    if attempt_idx + 1 < schedule.len() && !last_chunk_url.is_empty() {
                        deps.log(format!(
                            "[FILE] Replaying final chunk for fileId={final_file_id_str} (attempt {}/3)",
                            attempt_idx + 1
                        ));
                        if let Ok(replayed) = post_asyncfile_chunk(
                            &deps.http,
                            &session,
                            &last_chunk_url,
                            &filename,
                            &bytes[last_chunk_range.0..last_chunk_range.1],
                        )
                        .await
                        {
                            if !replayed.url.is_empty() {
                                final_url = replayed.url;
                                break;
                            }
                        }
                    }
                }
                deps.async_files.cleanup_closed_waiters(&final_file_id_str);
            }
        }
    }

    if final_url.is_empty() {
        fail("Hết thời gian chờ máy chủ hoàn tất tệp (file_done timeout). Vui lòng thử gửi lại.".to_string());
        return;
    }

    let msg_url = format!("{domain}{msg_ep}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
    let msg_payload = build_asyncfile_msg_params(
        &peer_id,
        is_group,
        &file_id_val,
        &final_url,
        &checksum,
        &filename,
        total_size,
        client_id,
        &session.imei,
    );

    let dec = match post_form_encrypted(&deps.http, &session, &msg_url, &msg_payload).await {
        Ok(v) => v,
        Err(err) => {
            fail(format!("Gửi tệp thất bại ({msg_ep}): {err}"));
            return;
        }
    };
    if let Some(ec) = dec.get("error_code").and_then(val_to_i64) {
        if ec != 0 {
            let em = dec
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Send failed");
            fail(format!("Gửi tệp thất bại (error_code={ec}: {em})"));
            return;
        }
    }

    let d = dec.get("data").filter(|v| v.is_object()).unwrap_or(&dec);
    let msg_id = d
        .get("msgId")
        .or_else(|| d.get("globalMsgId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-file-{client_id}"));

    let size_label = format_file_size(total_size);
    let content = if size_label.is_empty() {
        format!("[File] {filename}")
    } else {
        format!("[File] {filename} ({size_label})")
    };

    let msg = ChatMessage {
        msg_id,
        cli_msg_id: client_id.to_string(),
        conv_id: conv_id.clone(),
        sender_id: session.uid.clone(),
        sender_name: session.display_name.clone(),
        content: content.clone(),
        thumb_url: String::new(),
        file_url: final_url,
        quote_preview: String::new(),
        reactions: String::new(),
        timestamp_ms: client_id,
        is_self: true,
        msg_type: "share.file".to_string(),
    };
    if let Ok(st) = deps.storage.lock() {
        let _ = st.insert_message(&msg);
        let _ = st.update_conversation_preview(
            &conv_id,
            &peer_id,
            &peer_id,
            is_group,
            &content,
            client_id,
            0,
        );
    }
    deps.log(format!(
        "[MEDIA] File '{filename}' sent via asyncfile to {conv_id} (msg_id={}, chunks={total_chunk})",
        msg.msg_id
    ));
    deps.emit(AppEvent::UploadStatus {
        conv_id,
        message: None,
    });
    deps.emit(AppEvent::MessageSent(msg));
}

async fn handle_load_conversation_media(
    deps: WorkerDeps,
    session: Option<SessionInfo>,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    kind: ConvMediaKind,
    fetch_remote: bool,
) {
    let emit_local = |deps: &WorkerDeps, cid: &str, kind: ConvMediaKind, remote_syncing: bool| {
        if let Ok(st) = deps.storage.lock() {
            let items = st.load_conv_media(cid, kind, 400).unwrap_or_default();
            let total_in_conv = st.count_messages_for_conv(cid);
            deps.emit(AppEvent::ConversationMediaLoaded {
                conv_id: cid.to_string(),
                kind,
                items,
                total_in_conv,
                remote_syncing,
            });
        }
    };

    emit_local(&deps, &conv_id, kind, fetch_remote && session.is_some());
    if !fetch_remote {
        return;
    }

    let Some(sess) = session else { return };
    let is_send2me = !sess.send2me_id.is_empty()
        && (conv_id == sess.send2me_id || peer_id == sess.send2me_id);

    let remote_res = if is_group {
        fetch_group_mediastore_list_all(&deps.http, &sess, &conv_id, &peer_id, 5).await
    } else if is_send2me {
        fetch_send2me_mediastore_list_all(&deps.http, &sess, &conv_id, &peer_id, 5).await
    } else {
        let is_oa = false;
        fetch_cloud_history(&deps.http, &sess, &conv_id, &peer_id, false, is_oa, None).await
    };

    match remote_res {
        Ok(fetched) => {
            let added_count = fetched.len();
            if !fetched.is_empty() {
                if let Ok(mut st) = deps.storage.lock() {
                    let _ = st.insert_messages_batch(&fetched);
                    st.backfill_missing_sender_names();
                    st.reconcile_conversation_timestamps();
                }
            }
            emit_local(&deps, &conv_id, kind, false);
            deps.emit(AppEvent::ToastNotice {
                message: format!("Đã đồng bộ kho media/file ({added_count} mục từ máy chủ)"),
                is_error: false,
            });
        }
        Err(e) => {
            emit_local(&deps, &conv_id, kind, false);
            deps.emit(AppEvent::ToastNotice {
                message: format!("Không tải thêm được từ máy chủ: {e}"),
                is_error: true,
            });
        }
    }
}

async fn handle_load_group_members(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
) {
    match fetch_group_info_json(&deps.http, &session, &peer_id).await {
        Ok(g) => {
            let (total_members, members) = parse_group_members_response(&g);
            let prof_batch: Vec<(String, String, String)> = members
                .iter()
                .map(|m| (m.uid.clone(), m.name.clone(), m.avatar_url.clone()))
                .collect();
            if !prof_batch.is_empty() {
                if let Ok(mut st) = deps.storage.lock() {
                    let _ = st.upsert_user_profiles(&prof_batch);
                }
            }
            deps.emit(AppEvent::GroupMembersLoaded {
                conv_id,
                total_members,
                members,
            });
        }
        Err(e) => {
            deps.log(format!("[GROUP] Load members failed ({conv_id}): {e}"));
            deps.emit(AppEvent::ToastNotice {
                message: format!("Không tải được danh sách thành viên: {e}"),
                is_error: true,
            });
        }
    }
}

fn build_pin_conversation_payload(peer_id: &str, is_group: bool, pin: bool) -> Value {
    let clean = peer_id.trim().trim_start_matches(['g', 'u']);
    let token = if is_group {
        format!("g{clean}")
    } else {
        format!("u{clean}")
    };
    json!({
        "actionType": if pin { 1 } else { 2 },
        "conversations": [token],
    })
}

async fn handle_toggle_pin_conversation(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    pin: bool,
) {
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let url = format!("{domain}/api/pinconvers/updatev2?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
    let payload = build_pin_conversation_payload(&peer_id, is_group, pin);
    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if let Ok(st) = deps.storage.lock() {
                let _ = st.set_conversation_pinned(&conv_id, pin);
                if let Ok(convs) = st.load_conversations() {
                    deps.emit(AppEvent::ConversationsLoaded(convs));
                }
            }
            deps.emit(AppEvent::ToastNotice {
                message: if pin {
                    "Đã ghim hội thoại".to_string()
                } else {
                    "Đã bỏ ghim hội thoại".to_string()
                },
                is_error: false,
            });
        }
        Err(e) => {
            deps.log(format!("[PIN] Failed ({conv_id}): {e}"));
            deps.emit(AppEvent::ToastNotice {
                message: format!("Cập nhật ghim thất bại: {e}"),
                is_error: true,
            });
        }
    }
}

fn build_unread_mark_payload(
    peer_id: &str,
    is_group: bool,
    mark_unread: bool,
    cli_msg_id: &str,
    from_uid: &str,
    ts_ms: i64,
    imei: &str,
) -> (&'static str, Value) {
    let clean = peer_id.trim().trim_start_matches(['g', 'u']);
    if mark_unread {
        let item = json!({
            "id": clean,
            "cliMsgId": cli_msg_id,
            "fromUid": from_uid,
            "ts": ts_ms,
        });
        let inner = if is_group {
            json!({ "convsGroup": [item], "convsUser": [], "imei": imei })
        } else {
            json!({ "convsGroup": [], "convsUser": [item], "imei": imei })
        };
        ("/api/conv/addUnreadMark", json!({ "param": inner.to_string() }))
    } else {
        let inner = if is_group {
            json!({
                "convsGroup": [clean],
                "convsUser": [],
                "convsGroupData": [{ "id": clean, "ts": ts_ms }],
                "convsUserData": []
            })
        } else {
            json!({
                "convsGroup": [],
                "convsUser": [clean],
                "convsGroupData": [],
                "convsUserData": [{ "id": clean, "ts": ts_ms }]
            })
        };
        ("/api/conv/removeUnreadMark", json!({ "param": inner.to_string() }))
    }
}

async fn handle_toggle_mark_unread(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    mark_unread: bool,
) {
    let (cli_msg_id, from_uid, ts_ms) = if let Ok(st) = deps.storage.lock() {
        let latest = st.load_messages(&conv_id, 1).ok().and_then(|v| v.into_iter().last());
        if let Some(m) = latest {
            let cli = if m.cli_msg_id.is_empty() { m.msg_id } else { m.cli_msg_id };
            let from = if m.sender_id.is_empty() { peer_id.clone() } else { m.sender_id };
            (cli, from, m.timestamp_ms.max(now_ms()))
        } else {
            ("0".to_string(), peer_id.clone(), now_ms())
        }
    } else {
        ("0".to_string(), peer_id.clone(), now_ms())
    };

    let (ep, payload) = build_unread_mark_payload(
        &peer_id,
        is_group,
        mark_unread,
        &cli_msg_id,
        &from_uid,
        ts_ms,
        &session.imei,
    );
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let url = format!("{domain}{ep}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if let Ok(st) = deps.storage.lock() {
                let _ = st.set_conversation_manual_unread(&conv_id, mark_unread);
                if let Ok(convs) = st.load_conversations() {
                    deps.emit(AppEvent::ConversationsLoaded(convs));
                }
            }
            deps.emit(AppEvent::ToastNotice {
                message: if mark_unread {
                    "Đã đánh dấu chưa đọc".to_string()
                } else {
                    "Đã đánh dấu đã đọc".to_string()
                },
                is_error: false,
            });
        }
        Err(e) => {
            deps.log(format!("[UNREAD] Failed ({conv_id}): {e}"));
            deps.emit(AppEvent::ToastNotice {
                message: format!("Không cập nhật được trạng thái chưa đọc: {e}"),
                is_error: true,
            });
        }
    }
}

fn build_delete_message_payload(
    self_uid: &str,
    peer_id: &str,
    is_group: bool,
    msg: &ChatMessage,
    client_id: i64,
    imei: &str,
) -> (&'static str, Value) {
    let clean_peer = peer_id.trim().trim_start_matches('g');
    let cli_msg_id = if msg.cli_msg_id.trim().is_empty() {
        msg.msg_id.trim().to_string()
    } else {
        msg.cli_msg_id.trim().to_string()
    };
    let owner_id = if msg.sender_id.trim().is_empty() {
        self_uid.to_string()
    } else {
        msg.sender_id.trim().to_string()
    };
    let dest_id = if is_group {
        clean_peer.to_string()
    } else if owner_id != self_uid {
        self_uid.to_string()
    } else {
        clean_peer.to_string()
    };
    let msgs_arr = json!([{
        "cliMsgId": cli_msg_id,
        "globalMsgId": msg.msg_id.trim(),
        "ownerId": owner_id,
        "destId": dest_id,
    }]);
    if is_group {
        (
            "/api/group/deletemsg",
            json!({
                "grid": clean_peer,
                "cliMsgId": client_id,
                "msgs": msgs_arr,
                "onlyMe": 1
            }),
        )
    } else {
        (
            "/api/message/delete",
            json!({
                "toid": clean_peer,
                "cliMsgId": client_id,
                "msgs": msgs_arr,
                "onlyMe": 1,
                "imei": imei
            }),
        )
    }
}

async fn handle_delete_message_only_me(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    msg: ChatMessage,
) {
    let client_id = now_ms();
    if !msg.msg_id.starts_with("local-") {
        let (ep, payload) = build_delete_message_payload(
            &session.uid,
            &peer_id,
            is_group,
            &msg,
            client_id,
            &session.imei,
        );
        let domain = if is_group {
            session.domain_for("group", DEFAULT_GROUP_DOMAIN)
        } else {
            session.domain_for("chat", DEFAULT_CHAT_DOMAIN)
        };
        let url = format!("{domain}{ep}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
        if let Err(e) = post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
            deps.log(format!("[DELETE] Failed ({conv_id}): {e}"));
            deps.emit(AppEvent::ToastNotice {
                message: format!("Không xóa được tin nhắn: {e}"),
                is_error: true,
            });
            return;
        }
    }

    if let Ok(st) = deps.storage.lock() {
        let _ = st.delete_message_local(&conv_id, &msg.msg_id, &msg.cli_msg_id);
        if let Ok(convs) = st.load_conversations() {
            deps.emit(AppEvent::ConversationsLoaded(convs));
        }
    }
    deps.emit(AppEvent::MessageRemoved {
        conv_id,
        msg_id: msg.msg_id,
    });
    deps.emit(AppEvent::ToastNotice {
        message: "Đã xóa tin nhắn ở phía bạn".to_string(),
        is_error: false,
    });
}

fn extract_forwarded_filename(msg: &ChatMessage) -> String {
    if let Some(after) = msg.content.trim().strip_prefix("[File]") {
        let trimmed = after.trim();
        let before_size = trimmed
            .rfind(" (")
            .map(|idx| trimmed[..idx].trim())
            .unwrap_or(trimmed);
        if !before_size.is_empty() {
            return before_size.to_string();
        }
    }
    if let Ok(u) = url::Url::parse(&msg.file_url) {
        if let Some(last) = u.path_segments().and_then(|mut s| s.next_back()) {
            if !last.trim().is_empty() {
                return last.trim().to_string();
            }
        }
    }
    "forwarded.bin".to_string()
}

async fn download_forward_media_bytes(
    http: &reqwest::Client,
    raw_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let resp = http
        .get(raw_url)
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|e| format!("Tải media chuyển tiếp thất bại: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Tải media chuyển tiếp HTTP {}", resp.status()));
    }
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err("Tệp chuyển tiếp vượt quá kích thước cho phép.".to_string());
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Đọc media chuyển tiếp lỗi: {e}"))?;
    if bytes.is_empty() || bytes.len() > max_bytes {
        return Err("Kích thước media chuyển tiếp không hợp lệ.".to_string());
    }
    Ok(bytes.to_vec())
}

async fn handle_forward_message(
    deps: WorkerDeps,
    session: SessionInfo,
    target_conv_id: String,
    target_peer_id: String,
    target_is_group: bool,
    msg: ChatMessage,
) {
    if let Some(coords) = crate::map_view::extract_map_coords(&msg.msg_type, &msg.content, &msg.file_url) {
        handle_send_location(
            deps,
            session,
            target_conv_id,
            target_peer_id,
            target_is_group,
            coords.lat,
            coords.lon,
            coords.label,
        )
        .await;
        return;
    }

    if msg.msg_type == "chat.recommended" && !msg.file_url.trim().is_empty() {
        let text = msg.file_url.trim().to_string();
        handle_send_message(deps.clone(), session, target_conv_id, target_peer_id, target_is_group, text).await;
        deps.emit(AppEvent::ToastNotice {
            message: "Đã chuyển tiếp liên kết".to_string(),
            is_error: false,
        });
        return;
    }

    if matches!(msg.msg_type.as_str(), "chat.photo" | "chat.doodle" | "chat.gif") {
        let src_url = if !msg.file_url.trim().is_empty() {
            msg.file_url.trim()
        } else {
            msg.thumb_url.trim()
        };
        if src_url.starts_with("http://") || src_url.starts_with("https://") {
            if let Ok(bytes) = download_forward_media_bytes(&deps.http, src_url, 25 * 1024 * 1024).await {
                let (w, h) = image::load_from_memory(&bytes)
                    .map(|img| (img.width(), img.height()))
                    .unwrap_or((800, 600));
                handle_send_photo(
                    deps.clone(),
                    session,
                    target_conv_id,
                    target_peer_id,
                    target_is_group,
                    "forwarded_photo.png".to_string(),
                    bytes,
                    w,
                    h,
                    String::new(),
                )
                .await;
                deps.emit(AppEvent::ToastNotice {
                    message: "Đã chuyển tiếp hình ảnh".to_string(),
                    is_error: false,
                });
                return;
            }
        }
    }

    if msg.msg_type == "share.file"
        && (msg.file_url.starts_with("http://") || msg.file_url.starts_with("https://"))
    {
        if let Ok(bytes) = download_forward_media_bytes(&deps.http, msg.file_url.trim(), 50 * 1024 * 1024).await {
            let filename = extract_forwarded_filename(&msg);
            let checksum = hex::encode(Md5::digest(&bytes));
            handle_send_file_bytes(
                deps.clone(),
                session,
                target_conv_id,
                target_peer_id,
                target_is_group,
                filename,
                bytes,
                checksum,
            )
            .await;
            deps.emit(AppEvent::ToastNotice {
                message: "Đã chuyển tiếp tệp đính kèm".to_string(),
                is_error: false,
            });
            return;
        }
    }

    let forward_text = if !msg.file_url.trim().is_empty() && !msg.content.contains(msg.file_url.trim()) {
        if msg.content.trim().is_empty() {
            msg.file_url.clone()
        } else {
            format!("{}\n{}", msg.content.trim(), msg.file_url.trim())
        }
    } else if !msg.content.trim().is_empty() {
        msg.content.clone()
    } else {
        "[Tin nhắn chuyển tiếp]".to_string()
    };
    handle_send_message(
        deps.clone(),
        session,
        target_conv_id,
        target_peer_id,
        target_is_group,
        forward_text,
    )
    .await;
    deps.emit(AppEvent::ToastNotice {
        message: "Đã chuyển tiếp tin nhắn".to_string(),
        is_error: false,
    });
}

fn normalize_vn_phone(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if let Some(rest) = digits.strip_prefix('0') {
        format!("84{rest}")
    } else {
        digits
    }
}

async fn handle_lookup_user_by_phone(
    deps: WorkerDeps,
    session: SessionInfo,
    phone: String,
) {
    let norm = normalize_vn_phone(&phone);
    if norm.len() < 9 {
        deps.emit(AppEvent::PhoneLookupResult {
            phone,
            result: Err("Vui lòng nhập số điện thoại hợp lệ.".to_string()),
        });
        return;
    }

    let domain = session.domain_for("friend", DEFAULT_FRIEND_DOMAIN);
    let url = format!("{domain}/api/friend/profile/get");
    let payload = json!({
        "phone": norm,
        "avatar_size": 240,
        "language": "vi",
        "imei": session.imei,
    });
    let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) else {
        deps.emit(AppEvent::PhoneLookupResult {
            phone,
            result: Err("Không mã hóa được yêu cầu tìm SĐT.".to_string()),
        });
        return;
    };

    let resp = match deps
        .http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            deps.emit(AppEvent::PhoneLookupResult {
                phone,
                result: Err(format!("Lỗi mạng tìm SĐT: {e}")),
            });
            return;
        }
    };
    if !resp.status().is_success() {
        deps.emit(AppEvent::PhoneLookupResult {
            phone,
            result: Err(format!("Tìm SĐT HTTP {}", resp.status())),
        });
        return;
    }
    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            deps.emit(AppEvent::PhoneLookupResult {
                phone,
                result: Err(format!("Phản hồi tìm SĐT không hợp lệ ({e})")),
            });
            return;
        }
    };
    let outer_ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if outer_ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("Không tìm thấy");
        deps.emit(AppEvent::PhoneLookupResult {
            phone,
            result: Err(format!("Tìm SĐT error_code={outer_ec}: {em}")),
        });
        return;
    }
    let dec = decode_inner_envelope(&session, &root);
    if let Some(iec) = dec.get("error_code").and_then(val_to_i64) {
        if iec != 0 {
            let msg = if iec == 216 {
                "Số điện thoại không hợp lệ hoặc chưa đăng ký Zalo.".to_string()
            } else {
                dec.get("error_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Không tìm thấy tài khoản")
                    .to_string()
            };
            deps.emit(AppEvent::PhoneLookupResult {
                phone,
                result: Err(msg),
            });
            return;
        }
    }
    let u = dec.get("data").unwrap_or(&dec);
    let raw_uid = u
        .get("uid")
        .or_else(|| u.get("userId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty() && s != "0")
        .unwrap_or_default();
    let uid = canonical_conv_id(&raw_uid, false);
    if uid.is_empty() {
        deps.emit(AppEvent::PhoneLookupResult {
            phone,
            result: Err("Không tìm thấy tài khoản Zalo ứng với số này.".to_string()),
        });
        return;
    }
    let display_name = u
        .get("display_name")
        .or_else(|| u.get("displayName"))
        .or_else(|| u.get("zalo_name"))
        .or_else(|| u.get("zaloName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&uid)
        .to_string();
    let avatar_url = u
        .get("avatar")
        .and_then(|v| v.as_str())
        .and_then(normalize_media_url)
        .unwrap_or_default();
    let status = u
        .get("status")
        .or_else(|| u.get("statusMsg"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if !avatar_url.is_empty() {
        spawn_image_fetch(&deps, avatar_url.clone(), true);
    }
    deps.emit(AppEvent::PhoneLookupResult {
        phone: norm,
        result: Ok(PhoneLookupUser {
            uid,
            display_name,
            avatar_url,
            status,
            phone: phone.trim().to_string(),
        }),
    });
}

async fn handle_search_map_places(deps: WorkerDeps, req_id: u64, query: String) {
    let q = query.trim();
    if q.is_empty() {
        deps.emit(AppEvent::MapPlacesLoaded {
            req_id,
            query,
            places: Ok(Vec::new()),
        });
        return;
    }
    let url = format!(
        "https://nominatim.openstreetmap.org/search?format=json&limit=8&accept-language=vi&q={}",
        utf8_percent_encode(q, NON_ALPHANUMERIC)
    );
    match deps.public_http.get(&url).send().await {
        Ok(resp) => {
            if !resp.status().is_success() {
                deps.emit(AppEvent::MapPlacesLoaded {
                    req_id,
                    query,
                    places: Err(format!("Tìm địa điểm HTTP {}", resp.status())),
                });
                return;
            }
            let body = resp.text().await.unwrap_or_default();
            let parsed = crate::map_view::parse_nominatim_json(&body);
            deps.emit(AppEvent::MapPlacesLoaded {
                req_id,
                query,
                places: Ok(parsed),
            });
        }
        Err(e) => {
            deps.emit(AppEvent::MapPlacesLoaded {
                req_id,
                query,
                places: Err(format!("Lỗi tìm địa điểm: {e}")),
            });
        }
    }
}

async fn handle_send_quote(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    text: String,
    target: ChatMessage,
) {
    let client_id = now_ms();
    let cli_id = if target.cli_msg_id.is_empty() {
        target.msg_id.clone()
    } else {
        target.cli_msg_id.clone()
    };
    let cli_type = map_msg_type_code(&target.msg_type);
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/quote?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "grid": peer_id,
                "message": text,
                "clientId": client_id,
                "language": "vi",
                "qmsgOwner": target.sender_id,
                "qmsgId": target.msg_id,
                "qmsgCliId": cli_id,
                "qmsgType": cli_type,
                "qmsg": target.content,
                "qmsgTs": target.timestamp_ms,
                "visibility": 0
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/quote?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "toid": peer_id,
                "message": text,
                "clientId": client_id,
                "qmsgOwner": target.sender_id,
                "qmsgId": target.msg_id,
                "qmsgCliId": cli_id,
                "qmsgType": cli_type,
                "qmsgTs": target.timestamp_ms,
                "qmsg": target.content,
                "imei": session.imei
            }),
        )
    };

    match post_form_encrypted(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            let msg_id = dec
                .get("msgId")
                .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("local-q-{client_id}"));
            let quote_preview = format!(
                "{}: {}",
                if target.sender_name.is_empty() {
                    if target.is_self { "Bạn" } else { &target.sender_id }
                } else {
                    &target.sender_name
                },
                target.content
            );
            let msg = ChatMessage {
                msg_id,
                cli_msg_id: client_id.to_string(),
                conv_id: conv_id.clone(),
                sender_id: session.uid.clone(),
                sender_name: session.display_name.clone(),
                content: text.clone(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview,
                reactions: String::new(),
                timestamp_ms: client_id,
                is_self: true,
                msg_type: "webchat".to_string(),
            };
            if let Ok(st) = deps.storage.lock() {
                let _ = st.insert_message(&msg);
                let _ = st.update_conversation_preview(
                    &conv_id,
                    &peer_id,
                    &peer_id,
                    is_group,
                    &text,
                    client_id,
                    0,
                );
            }
            deps.log(format!("[MSG] Quote sent to {conv_id}"));
            deps.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            deps.log(format!("[MSG] Quote failed: {error}"));
            deps.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_reaction(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    msg_id: String,
    cli_msg_id: String,
    msg_type: String,
    r_icon: String,
    r_type: i32,
) {
    let domain = session.domain_for("reaction", DEFAULT_REACTION_DOMAIN);
    let client_id = now_ms();
    let c_msg_id: i64 = cli_msg_id
        .parse::<i64>()
        .or_else(|_| msg_id.parse::<i64>())
        .unwrap_or(client_id);
    let g_msg_id = if msg_id.starts_with("local-") {
        String::new()
    } else {
        msg_id.clone()
    };
    let inner_msg = json!({
        "rMsg": [{
            "gMsgID": g_msg_id,
            "cMsgID": c_msg_id,
            "msgType": map_msg_type_code(&msg_type)
        }],
        "rIcon": r_icon,
        "rType": r_type,
        "source": 6
    })
    .to_string();

    let react_item = json!({
        "message": inner_msg,
        "clientId": client_id
    });

    let (url, payload) = if is_group {
        (
            format!("{domain}/api/group/reaction?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "react_list": [react_item],
                "grid": peer_id,
                "imei": session.imei
            }),
        )
    } else {
        (
            format!("{domain}/api/message/reaction?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "react_list": [react_item],
                "toid": peer_id,
                "imei": session.imei
            }),
        )
    };

    match post_form_encrypted(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            let emoji = reaction_icon_to_emoji(&r_icon, r_type);
            if let Ok(st) = deps.storage.lock() {
                if let Some(updated) = st.append_message_reaction(&conv_id, &msg_id, emoji) {
                    deps.emit(AppEvent::MessageUpdated(updated));
                }
            }
            deps.log(format!("[REACT] Sent {emoji} to {msg_id}"));
        }
        Err(e) => deps.log(format!("[REACT] Failed: {e}")),
    }
}

async fn handle_undo_message(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    msg_id: String,
    cli_msg_id: String,
) {
    let client_id = now_ms();
    let cli_undo = if cli_msg_id.is_empty() {
        client_id.to_string()
    } else {
        cli_msg_id
    };
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/undomsg?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "msgId": msg_id,
                "grid": peer_id,
                "clientId": client_id,
                "visibility": 0,
                "cliMsgIdUndo": cli_undo,
                "imei": session.imei
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/undo?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "msgId": msg_id,
                "toid": peer_id,
                "clientId": client_id,
                "cliMsgIdUndo": cli_undo
            }),
        )
    };

    match post_form_encrypted(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if let Ok(st) = deps.storage.lock() {
                if let Some(updated) = st.mark_message_undone(&conv_id, &msg_id) {
                    deps.emit(AppEvent::MessageUpdated(updated));
                }
            }
            deps.log(format!("[UNDO] Recalled msg {msg_id}"));
        }
        Err(e) => {
            deps.log(format!("[UNDO] Failed: {e}"));
            deps.emit(AppEvent::SendFailed { conv_id, error: format!("Thu hồi lỗi: {e}") });
        }
    }
}

async fn send_typing_req(
    http: &reqwest::Client,
    session: &SessionInfo,
    peer_id: &str,
    is_group: bool,
) -> Result<(), String> {
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/typing?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({ "grid": peer_id, "imei": session.imei }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/typing?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({ "toid": peer_id, "destType": 3, "imei": session.imei }),
        )
    };
    post_form_encrypted(http, session, &url, &payload).await.map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn send_seen_req(
    http: &reqwest::Client,
    session: &SessionInfo,
    peer_id: &str,
    is_group: bool,
    msg_id: &str,
    cli_msg_id: &str,
    sender_id: &str,
    msg_type: &str,
) -> Result<(), String> {
    if msg_id.starts_with("local-") || msg_id.is_empty() {
        return Ok(());
    }
    if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        let url = format!("{domain}/api/group/delivered?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
        if let Ok(mid_num) = msg_id.parse::<i64>() {
            let payload = json!({
                "msg_ids": [mid_num],
                "grid": peer_id,
                "seen": 1
            });
            let _ = post_form_encrypted(http, session, &url, &payload).await;
        }
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        let url = format!("{domain}/api/message/seenv2?zpw_ver={API_VERSION}&zpw_type={API_TYPE}");
        let msg_infos = json!({
            "data": [{
                "cMsgId": if cli_msg_id.is_empty() { msg_id } else { cli_msg_id },
                "gMsgId": msg_id,
                "idTo": session.uid,
                "idFrom": sender_id,
                "msgType": map_msg_type_code(msg_type)
            }],
            "grid": ""
        })
        .to_string();
        let payload = json!({
            "msgInfos": msg_infos,
            "imei": session.imei
        });
        let _ = post_form_encrypted(http, session, &url, &payload).await;
    }
    Ok(())
}

fn map_msg_type_code(msg_type: &str) -> i32 {
    match msg_type {
        "chat.photo" | "chat.doodle" => 3,
        "chat.video.msg" | "chat.video.live.msg" => 44,
        "chat.voice" => 31,
        "chat.sticker" => 36,
        "share.file" => 46,
        _ => 1,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_sticker(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    sticker_id: i64,
    cate_id: i64,
    stype: i32,
    preview_url: String,
    thumb_override: Option<String>,
) {
    let client_id = now_ms();
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/sticker?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "grid": peer_id,
                "stickerId": sticker_id,
                "cateId": cate_id,
                "type": stype,
                "clientId": client_id,
                "imei": session.imei,
                "zsource": 704
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/sticker?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"),
            json!({
                "toid": peer_id,
                "stickerId": sticker_id,
                "cateId": cate_id,
                "type": stype,
                "clientId": client_id,
                "imei": session.imei,
                "zsource": 704
            }),
        )
    };

    match post_form_encrypted(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            let msg_id = dec
                .get("msgId")
                .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("local-stk-{client_id}"));
            let thumb_url = thumb_override.unwrap_or_else(|| {
                if !preview_url.is_empty() {
                    preview_url
                } else {
                    format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={sticker_id}&size=130")
                }
            });
            let msg = ChatMessage {
                msg_id,
                cli_msg_id: client_id.to_string(),
                conv_id: conv_id.clone(),
                sender_id: session.uid.clone(),
                sender_name: session.display_name.clone(),
                content: "[Sticker]".to_string(),
                thumb_url: thumb_url.clone(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: client_id,
                is_self: true,
                msg_type: "chat.sticker".to_string(),
            };
            if let Ok(st) = deps.storage.lock() {
                let _ = st.insert_message(&msg);
                let _ = st.update_conversation_preview(
                    &conv_id,
                    &peer_id,
                    &peer_id,
                    is_group,
                    "[Sticker]",
                    client_id,
                    0,
                );
            }
            spawn_image_fetch(&deps, thumb_url, false);
            deps.log(format!("[STICKER] Sent id={sticker_id} to {conv_id}"));
            deps.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            deps.log(format!("[STICKER] Send failed: {error}"));
            deps.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

fn reaction_icon_to_emoji(r_icon: &str, r_type: i32) -> &'static str {
    match r_type {
        5 | 10 => "❤️",
        3 => "👍",
        0 => "😆",
        2 => "😮",
        1 => "😢",
        4 => "😠",
        _ => match r_icon {
            "/-heart" => "❤️",
            "/-strong" => "👍",
            ":>" => "😆",
            ":o" => "😮",
            ":-((" => "😢",
            ":-h" => "😠",
            _ => "👍",
        },
    }
}

fn build_queue_pull_frames(
    storage: &Arc<Mutex<Storage>>,
    queues: &[(u16, u8)],
    bk_cmds: &HashMap<String, String>,
) -> Vec<Vec<u8>> {
    let mut frames = Vec::with_capacity(queues.len());
    for &(qc, qs) in queues {
        if NONE_IDS_QUEUES.contains(&qc) {
            let req_body = json!({
                "first": true,
                "reqId": gen_req_id(),
                "lastId": 1,
                "preIds": []
            })
            .to_string();
            frames.push(ws_build_frame(1, qc, qs, Some(&req_body)));
            continue;
        }

        let qkey = format!("{qc}_{qs}");
        let (last_id, pre_ids) = if let Ok(st) = storage.lock() {
            let primary_last = st.get_queue_last_id(&qkey);
            let use_backup = primary_last
                .as_deref()
                .map(|s| s == "1" || s == "0")
                .unwrap_or(true);
            let effective_key = if use_backup {
                bk_cmds
                    .get(&qkey)
                    .filter(|bk| {
                        st.get_queue_last_id(bk)
                            .as_deref()
                            .is_some_and(|v| v != "1" && v != "0")
                    })
                    .cloned()
                    .unwrap_or_else(|| qkey.clone())
            } else {
                qkey.clone()
            };
            let lid = st
                .get_queue_last_id(&effective_key)
                .unwrap_or_else(|| "1".to_string());
            let pids = st.get_queue_pre_ids(&effective_key);
            (lid, pids)
        } else {
            ("1".to_string(), Vec::new())
        };

        let req_body = json!({
            "first": true,
            "reqId": gen_req_id(),
            "lastId": last_id,
            "preIds": pre_ids
        })
        .to_string();
        frames.push(ws_build_frame(1, qc, qs, Some(&req_body)));
    }
    frames
}

fn build_queue_continuation_frame(
    storage: &Arc<Mutex<Storage>>,
    cmd: u16,
    sub_cmd: u8,
    last_id: &str,
) -> Vec<u8> {
    let qkey = format!("{cmd}_{sub_cmd}");
    let pre_ids = storage
        .lock()
        .ok()
        .map(|st| st.get_queue_pre_ids(&qkey))
        .unwrap_or_default();
    let req_body = json!({
        "first": false,
        "reqId": gen_req_id(),
        "lastId": last_id,
        "preIds": pre_ids
    })
    .to_string();
    ws_build_frame(1, cmd, sub_cmd, Some(&req_body))
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_loop(
    session: SessionInfo,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    async_files: Arc<AsyncFileWaiterHub>,
    mut cancel_rx: oneshot::Receiver<()>,
    mut repull_rx: mpsc::UnboundedReceiver<WsControlCmd>,
) {
    let emit = |ev: AppEvent| {
        let _ = event_tx.send(ev);
        (repaint)();
    };

    if session.zpw_ws.is_empty() {
        emit(AppEvent::WsStatusChanged(WsStatus::Error(
            "Không có zpw_ws URL".to_string(),
        )));
        return;
    }

    let backoffs = [2u64, 5, 10, 20, 30];
    let mut attempt = 0usize;
    let mut authen_rejects = 0u32;

    loop {
        if cancel_rx.try_recv().is_ok() {
            return;
        }

        let base_ws = &session.zpw_ws[attempt % session.zpw_ws.len()];
        let ws_url = build_ws_url(base_ws, now_ms());

        emit(AppEvent::WsStatusChanged(WsStatus::Connecting));
        emit_log(&event_tx, &repaint, format!("[WS] Connecting to {ws_url}"));

        let mut req = match ws_url.into_client_request() {
            Ok(r) => r,
            Err(e) => {
                emit(AppEvent::WsStatusChanged(WsStatus::Error(e.to_string())));
                return;
            }
        };
        let hdrs = req.headers_mut();
        if let Ok(val) = format!("zpw_sek={}", session.zpw_sek).parse() {
            hdrs.insert("Cookie", val);
        }
        if let Ok(val) = "https://chat.zalo.me".parse() {
            hdrs.insert("Origin", val);
        }
        if let Ok(val) = USER_AGENT.parse() {
            hdrs.insert("User-Agent", val);
        }

        match tokio_tungstenite::connect_async(req).await {
            Ok((mut ws_stream, resp_http)) => {
                emit_log(
                    &event_tx,
                    &repaint,
                    format!("[WS] Handshake HTTP {}, awaiting AUTHEN...", resp_http.status()),
                );
                let mut cipher_key: Option<String> = None;
                let mut authenticated = false;
                let mut offline_chat_cmds: HashSet<u16> = HashSet::new();
                let mut offline_ctrl_cmds: HashSet<u16> = HashSet::new();
                let mut cached_queues: Vec<(u16, u8)> = Vec::new();
                let mut bk_cmds: HashMap<String, String> = HashMap::new();
                let mut offline_pages_fetched: HashMap<(u16, u8), usize> = HashMap::new();
                let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
                ping_interval.tick().await;

                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            let _ = ws_stream.close(None).await;
                            return;
                        }
                        Some(wcmd) = repull_rx.recv() => {
                            if authenticated && !cached_queues.is_empty() {
                                offline_pages_fetched.clear();
                                if matches!(wcmd, WsControlCmd::FullResync) {
                                    if let Ok(st) = storage.lock() {
                                        let _ = st.reset_all_queue_cursors();
                                    }
                                }
                                let frames = build_queue_pull_frames(&storage, &cached_queues, &bk_cmds);
                                let mut send_failed = false;
                                for f in frames {
                                    if let Err(e) = ws_stream.send(Message::Binary(f.into())).await {
                                        emit_log(&event_tx, &repaint, format!("[WS] Repull send error: {e}"));
                                        send_failed = true;
                                        break;
                                    }
                                }
                                if send_failed {
                                    break;
                                }
                                emit_log(
                                    &event_tx,
                                    &repaint,
                                    match wcmd {
                                        WsControlCmd::FullResync => "[WS] Full resync: re-pulling all queues from lastId=1...",
                                        WsControlCmd::Repull => "[WS] Re-pulling offline/ctrl queues...",
                                    },
                                );
                            }
                        }
                        _ = ping_interval.tick() => {
                            if authenticated {
                                let ping_body = json!({ "eventId": now_ms() }).to_string();
                                let frame = ws_build_frame(
                                    1,
                                    ws_cmd::PING,
                                    ws_sub::KEEP_CONNECTION,
                                    Some(&ping_body),
                                );
                                if let Err(e) = ws_stream.send(Message::Binary(frame.into())).await {
                                    emit_log(&event_tx, &repaint, format!("[WS] Ping send error: {e}"));
                                    break;
                                }
                            }
                        }
                        frame_opt = ws_stream.next() => {
                            let msg = match frame_opt {
                                Some(Ok(m)) => m,
                                Some(Err(e)) => {
                                    emit_log(&event_tx, &repaint, format!("[WS] Read error: {e}"));
                                    break;
                                }
                                None => {
                                    emit_log(&event_tx, &repaint, "[WS] Stream closed by server");
                                    break;
                                }
                            };
                            match msg {
                                Message::Ping(p) => {
                                    if let Err(e) = ws_stream.send(Message::Pong(p)).await {
                                        emit_log(&event_tx, &repaint, format!("[WS] Pong send error: {e}"));
                                        break;
                                    }
                                }
                                Message::Close(cf) => {
                                    emit_log(&event_tx, &repaint, format!("[WS] Close frame: {cf:?}"));
                                    break;
                                }
                                Message::Binary(bytes) => {
                                    let Some((_ver, cmd, sub_cmd, raw_payload)) = ws_parse_header(&bytes) else {
                                        continue;
                                    };
                                    let Ok(text) = std::str::from_utf8(raw_payload) else { continue };
                                    let Ok(env) = serde_json::from_str::<Value>(text) else { continue };

                                    if cmd == ws_cmd::PING {
                                        continue;
                                    }

                                    let outer_ec = env.get("error_code").and_then(val_to_i64).unwrap_or(0);
                                    if cmd == ws_cmd::AUTHEN {
                                        if outer_ec != 0 {
                                            authen_rejects += 1;
                                            emit_log(
                                                &event_tx,
                                                &repaint,
                                                format!("[WS] AUTHEN rejected (error_code={outer_ec}, count={authen_rejects})"),
                                            );
                                            if authen_rejects >= 3 {
                                                emit(AppEvent::WsStatusChanged(WsStatus::Error(
                                                    "Phiên hết hạn — hãy đăng xuất và quét QR lại".to_string(),
                                                )));
                                            }
                                            break;
                                        }
                                        if let Some(k) = env.get("key").and_then(|v| v.as_str()) {
                                            cipher_key = Some(k.to_string());
                                        }
                                    } else if outer_ec != 0 {
                                        emit_log(
                                            &event_tx,
                                            &repaint,
                                            format!("[WS] cmd={cmd} sub={sub_cmd} error_code={outer_ec}"),
                                        );
                                        continue;
                                    }

                                    let enc_mode = env.get("encrypt").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                                    let data_field = match env.get("data") {
                                        Some(Value::String(s)) if !s.is_empty() => {
                                            match ws_decrypt_and_decompress(enc_mode, s, cipher_key.as_deref()) {
                                                Ok(dec) => serde_json::from_str::<Value>(&dec).unwrap_or(Value::String(dec)),
                                                Err(e) => {
                                                    emit_log(&event_tx, &repaint, format!("[WS] cmd={cmd} decrypt err: {e}"));
                                                    if cmd == ws_cmd::AUTHEN {
                                                        break;
                                                    }
                                                    continue;
                                                }
                                            }
                                        }
                                        Some(other) => other.clone(),
                                        None => Value::Null,
                                    };

                                    if cmd == ws_cmd::AUTHEN {
                                        attempt = 0;
                                        authen_rejects = 0;
                                        authenticated = true;
                                        emit(AppEvent::WsStatusChanged(WsStatus::Connected));
                                        emit_log(&event_tx, &repaint, "[WS] AUTHEN OK — Realtime active!");

                                        let auth_root = data_field.get("data").unwrap_or(&data_field);
                                        bk_cmds.clear();
                                        if let Some(bk_obj) = auth_root.get("bk_cmds").and_then(|v| v.as_object()) {
                                            for (k, v) in bk_obj {
                                                if let Some(vs) = v.as_str() {
                                                    bk_cmds.insert(k.clone(), vs.to_string());
                                                }
                                            }
                                        }
                                        let mut qlist = Vec::new();
                                        let mut cqlist = Vec::new();
                                        if let Some(arr) = auth_root.get("qCmds").and_then(|v| v.as_array()) {
                                            for q in arr {
                                                let qc = q.get("cmd").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                                                let qs = q.get("subCmd").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                                                if qc > 0 {
                                                    offline_chat_cmds.insert(qc);
                                                    qlist.push((qc, qs));
                                                }
                                            }
                                        }
                                        if let Some(arr) = auth_root.get("ctrl_qCmds").and_then(|v| v.as_array()) {
                                            for q in arr {
                                                let qc = q.get("cmd").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
                                                let qs = q.get("subCmd").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                                                if qc > 0 {
                                                    offline_ctrl_cmds.insert(qc);
                                                    cqlist.push((qc, qs));
                                                }
                                            }
                                        }
                                        emit_log(
                                            &event_tx,
                                            &repaint,
                                            format!("[WS] Pulling {} chat queues {:?} + {} ctrl queues {:?}", qlist.len(), qlist, cqlist.len(), cqlist),
                                        );
                                        cached_queues = qlist.into_iter().chain(cqlist.into_iter()).collect();
                                        let frames = build_queue_pull_frames(&storage, &cached_queues, &bk_cmds);
                                        let mut send_failed = false;
                                        for f in frames {
                                            if let Err(e) = ws_stream.send(Message::Binary(f.into())).await {
                                                emit_log(&event_tx, &repaint, format!("[WS] Pull send error: {e}"));
                                                send_failed = true;
                                                break;
                                            }
                                        }
                                        if send_failed {
                                            break;
                                        }
                                        continue;
                                    }

                                    let is_clear_unreads = cmd == ws_cmd::CLEAR_UNREADS_1_1
                                        || cmd == ws_cmd::CLEAR_UNREADS_GROUP;
                                    if is_clear_unreads {
                                        let is_grp = cmd == ws_cmd::CLEAR_UNREADS_GROUP;
                                        let inner = decode_inner_envelope(&session, &data_field);
                                        let root = inner.get("data").unwrap_or(&inner);
                                        let mut clear_ids = Vec::new();
                                        let mut seen_updates = Vec::new();
                                        if let Some(id_to) = root.get("idTo").map(val_to_str).filter(|s| !s.is_empty() && s != "0") {
                                            let cid = if is_grp && !id_to.starts_with('g') { format!("g{id_to}") } else { id_to };
                                            let lmid = root.get("lastMsgId").map(val_to_str).unwrap_or_default();
                                            seen_updates.push((cid.clone(), lmid));
                                            clear_ids.push(cid);
                                        }
                                        for (cid, _, _, lmid) in parse_clear_unreads_entries(&inner) {
                                            seen_updates.push((cid.clone(), lmid));
                                            clear_ids.push(cid);
                                        }
                                        if !clear_ids.is_empty() {
                                            if let Ok(mut st) = storage.lock() {
                                                for (cid, lmid) in seen_updates {
                                                    st.update_last_seen_msg_id(&cid, &lmid);
                                                }
                                                for cid in clear_ids {
                                                    let _ = st.clear_unread(&cid);
                                                }
                                                st.reconcile_unread_counts();
                                                if let Ok(convs) = st.load_conversations() {
                                                    emit(AppEvent::ConversationsLoaded(convs));
                                                }
                                            }
                                        }
                                        continue;
                                    }

                                    if cmd == ws_cmd::PUSH_STATUS_1_1 || cmd == ws_cmd::PUSH_STATUS_GROUP {
                                        let is_grp = cmd == ws_cmd::PUSH_STATUS_GROUP;
                                        let inner = decode_inner_envelope(&session, &data_field);
                                        let updates = extract_status_seen_updates(&inner, is_grp, &session.uid);
                                        if !updates.is_empty() {
                                            if let Ok(mut st) = storage.lock() {
                                                for (cid, lmid) in updates {
                                                    st.update_last_seen_msg_id(&cid, &lmid);
                                                }
                                                st.reconcile_unread_counts();
                                                if let Ok(convs) = st.load_conversations() {
                                                    emit(AppEvent::ConversationsLoaded(convs));
                                                }
                                            }
                                        }
                                        continue;
                                    }

                                    let is_ctrl = offline_ctrl_cmds.contains(&cmd)
                                        || cmd == ws_cmd::CTRL_ACTION
                                        || cmd == ws_cmd::CTRL_PUSH_REACT
                                        || cmd == ws_cmd::CTRL_PULL_REACT
                                        || cmd == ws_cmd::CTRL_PULL_REACT_BIG_GR
                                        || cmd == ws_cmd::CTRL_PUSH_CLEAR_REACT
                                        || cmd == ws_cmd::CTRL_PUSH_CTRL
                                        || cmd == ws_cmd::CTRL_PULL_CTRL;

                                    if is_ctrl {
                                        let meta = process_control_frame(
                                            &session,
                                            &data_field,
                                            &storage,
                                            &event_tx,
                                            &repaint,
                                            &internal_tx,
                                            &async_files,
                                        );
                                        if !NONE_IDS_QUEUES.contains(&cmd) {
                                            if let Some(last_id) = &meta.last_action_id {
                                                if let Ok(st) = storage.lock() {
                                                    let _ = st.record_queue_cursor(&format!("{cmd}_{sub_cmd}"), last_id);
                                                }
                                            }
                                        }
                                        if meta.more {
                                            let pages = offline_pages_fetched.entry((cmd, sub_cmd)).or_insert(0);
                                            if *pages < 100 {
                                                *pages += 1;
                                                if let Some(last_id) = &meta.last_action_id {
                                                    let f = build_queue_continuation_frame(
                                                        &storage, cmd, sub_cmd, last_id,
                                                    );
                                                    if let Err(e) = ws_stream.send(Message::Binary(f.into())).await {
                                                        emit_log(&event_tx, &repaint, format!("[WS] Ctrl continuation send error: {e}"));
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        continue;
                                    }

                                    let is_offline_chat = offline_chat_cmds.contains(&cmd);
                                    let is_msg_cmd = is_offline_chat
                                        || cmd == ws_cmd::PUSH_MSG_1_1
                                        || cmd == ws_cmd::PUSH_MSG_GROUP
                                        || cmd == ws_cmd::PUSH_MISS_MSG
                                        || cmd == ws_cmd::GET_MSG
                                        || cmd == ws_cmd::PRELOAD;

                                    if is_msg_cmd {
                                        let meta = process_incoming_push(
                                            cmd,
                                            is_offline_chat,
                                            &session,
                                            &data_field,
                                            &storage,
                                            &event_tx,
                                            &repaint,
                                            &internal_tx,
                                        );

                                        if is_offline_chat {
                                            if !NONE_IDS_QUEUES.contains(&cmd) {
                                                if let Some(last_id) = &meta.last_action_id {
                                                    if let Ok(st) = storage.lock() {
                                                        let _ = st.record_queue_cursor(&format!("{cmd}_{sub_cmd}"), last_id);
                                                    }
                                                }
                                            }
                                            if let Ok(mut st) = storage.lock() {
                                                st.reconcile_conversation_timestamps();
                                                st.reconcile_unread_counts();
                                                if let Ok(convs) = st.load_conversations() {
                                                    emit(AppEvent::ConversationsLoaded(convs));
                                                }
                                            }
                                            if meta.more {
                                                let pages = offline_pages_fetched.entry((cmd, sub_cmd)).or_insert(0);
                                                if *pages < 100 {
                                                    *pages += 1;
                                                    if let Some(last_id) = &meta.last_action_id {
                                                        let f = build_queue_continuation_frame(
                                                            &storage, cmd, sub_cmd, last_id,
                                                        );
                                                        if let Err(e) = ws_stream.send(Message::Binary(f.into())).await {
                                                            emit_log(&event_tx, &repaint, format!("[WS] Offline continuation send error: {e}"));
                                                            break;
                                                        }
                                                    }
                                                }
                                            } else {
                                                emit(AppEvent::SyncStatusChanged("Realtime + Đã đồng bộ".to_string()));
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            Err(e) => {
                emit_log(&event_tx, &repaint, format!("[WS] Connect failed: {e}"));
            }
        }

        let wait_s = backoffs[attempt.min(backoffs.len() - 1)];
        attempt += 1;
        if authen_rejects < 3 {
            emit(AppEvent::WsStatusChanged(WsStatus::Error(format!(
                "Mất kết nối, thử lại sau {wait_s}s..."
            ))));
        }
        tokio::select! {
            _ = &mut cancel_rx => return,
            _ = tokio::time::sleep(Duration::from_secs(wait_s)) => {}
        }
    }
}

struct PushMeta {
    last_action_id: Option<String>,
    more: bool,
}

fn decode_inner_envelope(session: &SessionInfo, outer: &Value) -> Value {
    match outer.get("data") {
        Some(Value::String(s)) if !s.is_empty() => {
            if let Ok(dec) = session_decode_aes(&session.zpw_enk, s) {
                serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
            } else {
                serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
            }
        }
        Some(other) => other.clone(),
        None => outer.clone(),
    }
}

fn extract_last_action_and_more(payload_root: &Value) -> PushMeta {
    let reset_id = payload_root
        .get("resetLastActionId")
        .map(val_to_str)
        .filter(|s| !s.is_empty() && s != "0");
    let last_action_id = reset_id.or_else(|| {
        payload_root
            .get("lastActionId")
            .map(val_to_str)
            .filter(|s| !s.is_empty())
    });
    let more = payload_root
        .get("more")
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            _ => false,
        })
        .unwrap_or(false);
    PushMeta {
        last_action_id,
        more,
    }
}

fn process_control_frame(
    session: &SessionInfo,
    outer: &Value,
    storage: &Arc<Mutex<Storage>>,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    async_files: &Arc<AsyncFileWaiterHub>,
) -> PushMeta {
    let inner = decode_inner_envelope(session, outer);
    let root = inner.get("data").unwrap_or(&inner);

    let clear_entries = parse_clear_unreads_entries(root);
    if !clear_entries.is_empty() {
        if let Ok(mut st) = storage.lock() {
            for (cid, _pid, _is_grp, lmid) in clear_entries {
                st.update_last_seen_msg_id(&cid, &lmid);
            }
            st.reconcile_unread_counts();
            if let Ok(convs) = st.load_conversations() {
                let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
                (repaint)();
            }
        }
    }

    for (list_key, is_group, is_clear) in [
        ("reacts", false, false),
        ("reactGroups", true, false),
        ("clearReacts", false, true),
        ("clearReactGroups", true, true),
    ] {
        if let Some(arr) = root.get(list_key).and_then(|v| v.as_array()) {
            for r in arr {
                let to_uid = r
                    .get("toUid")
                    .or_else(|| r.get("idTo"))
                    .map(val_to_str)
                    .unwrap_or_default();
                let from_uid = r.get("fromUid").map(val_to_str).unwrap_or_default();
                let conv_id = if is_group {
                    canonical_conv_id(&to_uid, true)
                } else if from_uid == session.uid || from_uid == "0" {
                    canonical_conv_id(&to_uid, false)
                } else {
                    canonical_conv_id(&from_uid, false)
                };
                if conv_id.is_empty() {
                    continue;
                }
                let params_val = r
                    .get("content")
                    .and_then(|c| c.get("params"))
                    .or_else(|| r.get("content"))
                    .unwrap_or(r);
                let parsed = match params_val {
                    Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                    other => other.clone(),
                };
                let r_icon = parsed.get("rIcon").and_then(|v| v.as_str()).unwrap_or("");
                let r_type = parsed.get("rType").and_then(val_to_i64).unwrap_or(3) as i32;
                let emoji = reaction_icon_to_emoji(r_icon, r_type);
                if let Some(rmsg) = parsed.get("rMsg").and_then(|v| v.as_array()) {
                    for target in rmsg {
                        let mid = target
                            .get("gMsgID")
                            .map(val_to_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| target.get("cMsgID").map(val_to_str).unwrap_or_default());
                        if !mid.is_empty() {
                            if let Ok(st) = storage.lock() {
                                let updated = if is_clear {
                                    st.clear_message_reactions(&conv_id, &mid)
                                } else {
                                    st.append_message_reaction(&conv_id, &mid, emoji)
                                };
                                if let Some(updated) = updated {
                                    let _ = event_tx.send(AppEvent::MessageUpdated(updated));
                                    (repaint)();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut need_refresh_pins_unreads = false;
    let mut group_refresh_ids = Vec::new();
    let mut transfer_signal_seen = false;

    if let Some(ctrls) = root.get("controls").and_then(|v| v.as_array()) {
        for c in ctrls {
            let content_val = match c.get("content") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
                Some(other) => other.clone(),
                None => Value::Null,
            };
            let act = content_val
                .get("act")
                .or_else(|| c.get("act"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let act_type = content_val
                .get("act_type")
                .or_else(|| c.get("act_type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let msg_type = content_val
                .get("msgType")
                .or_else(|| c.get("msgType"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let data_obj = match content_val.get("data") {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null)
                }
                Some(other) => other.clone(),
                None => content_val.clone(),
            };

            if act == "transfer_after_login" {
                transfer_signal_seen = true;
                if act_type != "transfer_sync2" {
                    let temp_key = data_obj
                        .get("temp_key")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let imei = data_obj
                        .get("imei")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let ts = content_val
                        .get("ts")
                        .or_else(|| c.get("ts"))
                        .and_then(val_to_i64)
                        .unwrap_or(0);
                    if !temp_key.is_empty() {
                        let _ = internal_tx.send(InternalMsg::TransferAfterLoginReceived {
                            temp_key,
                            imei,
                            ts,
                        });
                    }
                }
                continue;
            }
            if act == "user_confirm" {
                let pc_name = data_obj
                    .get("pc_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let public_key = data_obj
                    .get("public_key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let user_action = data_obj.get("user_action").and_then(val_to_i64).unwrap_or(-1);
                let _ = internal_tx.send(InternalMsg::MobileSyncUserConfirm {
                    pc_name,
                    public_key,
                    user_action,
                });
                continue;
            }
            if act == "transfer_error" {
                let pc_name = data_obj
                    .get("pc_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let public_key = data_obj
                    .get("public_key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let status = data_obj.get("status").and_then(val_to_i64).unwrap_or(0);
                let error_code = data_obj.get("error_code").and_then(val_to_i64).unwrap_or(0);
                let _ = internal_tx.send(InternalMsg::MobileSyncTransferError {
                    pc_name,
                    public_key,
                    status,
                    error_code,
                });
                continue;
            }
            if let Some((file_id, url)) = extract_file_done_event(c, &content_val, &data_obj) {
                async_files.complete(&file_id, &url);
                emit_log(
                    event_tx,
                    repaint,
                    format!("[FILE] WS file_done fileId={file_id} ({})", safe_url_diag_str(&url)),
                );
                continue;
            }
            if act == "syncmsg_info" {
                if let Some(info) = parse_syncmsg_info_control(&data_obj) {
                    let _ = internal_tx.send(InternalMsg::MobileSyncBackupReady(info));
                }
                continue;
            }
            if act.contains("pin") || act.contains("unread") {
                need_refresh_pins_unreads = true;
                continue;
            }

            if act == "join" || act == "leave" || act.contains("group") {
                let gid = data_obj
                    .get("groupId")
                    .or_else(|| data_obj.get("grid"))
                    .or_else(|| c.get("toUid"))
                    .map(val_to_str)
                    .unwrap_or_default();
                if !gid.is_empty() && gid != "0" {
                    group_refresh_ids.push(gid);
                }
            }

            let is_undo = act.contains("undo") || msg_type == "chat.undo";
            let is_delete = act.contains("delete")
                || msg_type == "chat.delete"
                || msg_type == "chat.delete.everyone";
            if !is_undo && !is_delete {
                continue;
            }
            let is_group = c.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0
                || data_obj.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0;
            let to_uid = c
                .get("toUid")
                .or_else(|| c.get("idTo"))
                .or_else(|| data_obj.get("idTo"))
                .map(val_to_str)
                .unwrap_or_default();
            let from_uid = c
                .get("fromUid")
                .or_else(|| c.get("uidFrom"))
                .or_else(|| data_obj.get("uidFrom"))
                .map(val_to_str)
                .unwrap_or_default();
            let conv_id = if is_group {
                canonical_conv_id(&to_uid, true)
            } else if from_uid == session.uid || from_uid == "0" || from_uid.is_empty() {
                canonical_conv_id(&to_uid, false)
            } else {
                canonical_conv_id(&from_uid, false)
            };
            let mid = data_obj
                .get("msgId")
                .or_else(|| data_obj.get("globalMsgId"))
                .or_else(|| data_obj.get("cliMsgId"))
                .or_else(|| c.get("msgId"))
                .map(val_to_str)
                .unwrap_or_default();
            if !conv_id.is_empty() && !mid.is_empty() {
                if let Ok(st) = storage.lock() {
                    let updated_opt = if is_undo {
                        st.mark_message_undone(&conv_id, &mid)
                    } else {
                        st.mark_message_deleted(&conv_id, &mid)
                    };
                    if let Some(updated) = updated_opt {
                        st.reconcile_conversation_timestamps();
                        let _ = event_tx.send(AppEvent::MessageUpdated(updated));
                        if let Some(conv) = st.get_conversation(&conv_id) {
                            let _ = event_tx.send(AppEvent::ConversationUpdated(conv));
                        }
                        (repaint)();
                    }
                }
            }
        }
    }

    if transfer_signal_seen {
        emit_log(
            event_tx,
            repaint,
            "[SYNC] Mobile transfer_after_login signal detected (ready for CrossDB sync)",
        );
    }
    if need_refresh_pins_unreads {
        let _ = internal_tx.send(InternalMsg::RefreshPinsAndUnreads);
    }
    if !group_refresh_ids.is_empty() {
        group_refresh_ids.sort();
        group_refresh_ids.dedup();
        let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(group_refresh_ids));
    }

    extract_last_action_and_more(root)
}

fn extract_messages_from_envelope_with_meta(
    envelope: &Value,
    self_uid: &str,
    default_is_group: bool,
) -> (Vec<ChatMessage>, Vec<(String, String, i64)>) {
    let payload_root = envelope.get("data").unwrap_or(envelope);
    let mut extracted = Vec::new();
    let mut sticker_refs = Vec::new();

    for (key, is_grp) in [
        ("msgs", false),
        ("groupMsgs", true),
        ("pageMsgs", false),
        ("allmsgs", false),
    ] {
        if let Some(arr) = payload_root.get(key).and_then(|v| v.as_array()) {
            for item in arr {
                let eff_grp = is_grp || item.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0;
                if let Some((m, sid_opt)) = parse_ws_msg_with_meta(item, eff_grp, self_uid) {
                    if let Some(sid) = sid_opt.filter(|&v| v > 0) {
                        sticker_refs.push((m.conv_id.clone(), m.msg_id.clone(), sid));
                    }
                    extracted.push(m);
                }
            }
        }
    }
    if extracted.is_empty() && payload_root.get("content").is_some() {
        if let Some((m, sid_opt)) = parse_ws_msg_with_meta(payload_root, default_is_group, self_uid) {
            if let Some(sid) = sid_opt.filter(|&v| v > 0) {
                sticker_refs.push((m.conv_id.clone(), m.msg_id.clone(), sid));
            }
            extracted.push(m);
        }
    }
    (extracted, sticker_refs)
}

#[allow(clippy::too_many_arguments)]
fn process_incoming_push(
    cmd: u16,
    is_offline_batch: bool,
    session: &SessionInfo,
    outer: &Value,
    storage: &Arc<Mutex<Storage>>,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) -> PushMeta {
    let inner_data = decode_inner_envelope(session, outer);
    let payload_root = inner_data.get("data").unwrap_or(&inner_data);
    let PushMeta { last_action_id, more } = extract_last_action_and_more(payload_root);

    let seen_updates = extract_status_seen_updates(payload_root, false, &session.uid);
    if !seen_updates.is_empty() {
        if let Ok(st) = storage.lock() {
            for (cid, lmid) in &seen_updates {
                st.update_last_seen_msg_id(cid, lmid);
            }
        }
    }

    let (extracted, sticker_refs) =
        extract_messages_from_envelope_with_meta(&inner_data, &session.uid, cmd == ws_cmd::PUSH_MSG_GROUP);
    if !extracted.is_empty() {
        emit_log(
            event_tx,
            repaint,
            format!("[WS] cmd={cmd} received {} messages (more={more})", extracted.len()),
        );
    }

    let mut unknown_uids = Vec::new();
    let mut unknown_gids = Vec::new();
    let now = now_ms();
    let had_extracted = !extracted.is_empty();
    for mut msg in extracted {
        let is_group = msg.conv_id.starts_with('g');
        let peer_id = msg.conv_id.trim_start_matches('g').to_string();

        if let Ok(st) = storage.lock() {
            if !msg.is_self && msg.sender_name.is_empty() && !msg.sender_id.is_empty() {
                if let Some(name) = st.get_user_name(&msg.sender_id) {
                    msg.sender_name = name;
                }
            }
        }

        let display_sender = if !is_group && !msg.is_self && !msg.sender_name.is_empty() {
            msg.sender_name.clone()
        } else {
            peer_id.clone()
        };

        let mut notify_title = if !msg.sender_name.is_empty() {
            msg.sender_name.clone()
        } else {
            "LVZ".to_string()
        };

        let preview_text = if msg.msg_type == "chat.recommended" {
            format_link_sidebar_preview(&msg.content, &msg.file_url)
        } else {
            msg.content.clone()
        };

        if let Ok(st) = storage.lock() {
            let _ = st.insert_message(&msg);
            let unread_delta = if msg.is_self || is_offline_batch { 0 } else { 1 };
            let _ = st.update_conversation_preview(
                &msg.conv_id,
                &peer_id,
                &display_sender,
                is_group,
                &preview_text,
                msg.timestamp_ms,
                unread_delta,
            );
            if let Some(conv) = st.get_conversation(&msg.conv_id) {
                if !conv.name.is_empty() && conv.name != conv.peer_id {
                    notify_title = if is_group && !msg.sender_name.is_empty() {
                        format!("{} — {}", conv.name, msg.sender_name)
                    } else {
                        conv.name.clone()
                    };
                }
                if is_group && (conv.name.is_empty() || conv.name == conv.peer_id || conv.name == conv.id) {
                    unknown_gids.push(conv.peer_id);
                } else if !is_group && (conv.name.is_empty() || conv.name == conv.peer_id || conv.name == conv.id) {
                    unknown_uids.push(conv.peer_id);
                }
            }
            if !msg.is_self && msg.sender_name.is_empty() && !msg.sender_id.is_empty() {
                unknown_uids.push(msg.sender_id.clone());
            }
        }

        let should_notify = !msg.is_self
            && (!is_offline_batch || (now - msg.timestamp_ms).abs() < 120_000);
        if should_notify {
            let _ = event_tx.send(AppEvent::NotifyUser {
                title: notify_title,
                body: preview_text,
            });
        }

        let _ = event_tx.send(AppEvent::IncomingMessage(msg));
        (repaint)();
    }

    if (had_extracted || !seen_updates.is_empty()) && !is_offline_batch {
        if let Ok(mut st) = storage.lock() {
            st.reconcile_unread_counts();
            if let Ok(convs) = st.load_conversations() {
                let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
                (repaint)();
            }
        }
    }

    if !unknown_uids.is_empty() {
        unknown_uids.sort();
        unknown_uids.dedup();
        let _ = internal_tx.send(InternalMsg::UnknownUidsDiscovered(unknown_uids));
    }
    if !unknown_gids.is_empty() {
        unknown_gids.sort();
        unknown_gids.dedup();
        let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(unknown_gids));
    }
    if !sticker_refs.is_empty() {
        let _ = internal_tx.send(InternalMsg::StickersDiscovered(sticker_refs));
    }

    PushMeta {
        last_action_id,
        more,
    }
}

#[allow(dead_code)]
pub fn parse_ws_msg(item: &Value, is_group: bool, self_uid: &str) -> Option<ChatMessage> {
    parse_ws_msg_with_meta(item, is_group, self_uid).map(|(m, _)| m)
}

pub fn parse_ws_msg_with_meta(
    item: &Value,
    is_group: bool,
    self_uid: &str,
) -> Option<(ChatMessage, Option<i64>)> {
    let uid_from_raw = item.get("uidFrom").map(val_to_str).unwrap_or_default();
    let id_to_raw = item.get("idTo").map(val_to_str).unwrap_or_default();
    let uid_from = if uid_from_raw.trim() == "0" {
        "0".to_string()
    } else {
        canonical_conv_id(&uid_from_raw, false)
    };
    let clean_self = canonical_conv_id(self_uid, false);
    let self_cmp = if clean_self.is_empty() {
        self_uid.trim()
    } else {
        clean_self.as_str()
    };
    let id_to = if is_group {
        id_to_raw
    } else {
        canonical_conv_id(&id_to_raw, false)
    };
    let is_self = uid_from == "0" || (!self_cmp.is_empty() && uid_from == self_cmp);

    let conv_id = if is_group {
        canonical_conv_id(&id_to, true)
    } else if is_self && id_to != "0" && !id_to.is_empty() {
        id_to.clone()
    } else if !uid_from.is_empty() && uid_from != "0" {
        uid_from.clone()
    } else {
        id_to.clone()
    };

    if conv_id.is_empty() {
        return None;
    }

    let msg_id = item
        .get("msgId")
        .or_else(|| item.get("cliMsgId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("ws-{}", now_ms()));
    let cli_msg_id = item.get("cliMsgId").map(val_to_str).unwrap_or_default();
    let msg_type = item
        .get("msgType")
        .and_then(|v| v.as_str())
        .unwrap_or("webchat")
        .to_string();

    let (content, thumb_url, file_url, sticker_id) =
        parse_rich_content(item.get("content"), &msg_type);

    let quote_preview = item
        .get("quote")
        .map(|q| {
            let qowner = q.get("fromD").and_then(|v| v.as_str()).unwrap_or("Trả lời");
            let qmsg = q.get("msg").and_then(|v| v.as_str()).unwrap_or("");
            if qmsg.is_empty() {
                String::new()
            } else {
                format!("{qowner}: {qmsg}")
            }
        })
        .unwrap_or_default();

    let raw_ts = item.get("ts").and_then(val_to_i64).unwrap_or_else(now_ms);
    let timestamp_ms = normalize_ts_ms(raw_ts);

    let sender_name = item
        .get("dName")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let msg = ChatMessage {
        msg_id,
        cli_msg_id,
        conv_id,
        sender_id: if is_self {
            self_cmp.to_string()
        } else {
            uid_from
        },
        sender_name,
        content,
        thumb_url,
        file_url,
        quote_preview,
        reactions: String::new(),
        timestamp_ms,
        is_self,
        msg_type,
    };
    Some((msg, sticker_id))
}

fn first_valid_url(obj: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(raw) = obj.get(k).and_then(|v| v.as_str()) {
            if let Some(clean) = normalize_media_url(raw) {
                return clean;
            }
        }
    }
    String::new()
}

fn first_valid_image_url(obj: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(raw) = obj.get(k).and_then(|v| v.as_str()) {
            if let Some(clean) = normalize_media_url(raw) {
                if !is_jxl_url(&clean) {
                    return clean;
                }
            }
        }
    }
    first_valid_url(obj, keys)
}

fn parse_nested_params(obj: &Value) -> Option<Value> {
    match obj.get("params") {
        Some(Value::Object(_)) => obj.get("params").cloned(),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).ok(),
        _ => None,
    }
}

fn parse_rich_content(
    raw_content: Option<&Value>,
    msg_type: &str,
) -> (String, String, String, Option<i64>) {
    let parsed_obj: Option<Value> = match raw_content {
        Some(Value::Object(_)) => raw_content.cloned(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                serde_json::from_str::<Value>(trimmed).ok()
            } else {
                return (s.clone(), String::new(), String::new(), None);
            }
        }
        _ => None,
    };

    let Some(obj) = parsed_obj else {
        return (format!("[{msg_type}]"), String::new(), String::new(), None);
    };

    let params_val = parse_nested_params(&obj);
    let title = obj
        .get("title")
        .or_else(|| obj.get("description"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if msg_type == "chat.sticker" {
        let sid = obj
            .get("id")
            .or_else(|| obj.get("stickerId"))
            .and_then(val_to_i64)
            .filter(|&v| v > 0);
        let inline_sprite = first_valid_url(&obj, &["stickerSpriteUrl"]);
        let inline_thumb = if !inline_sprite.is_empty() {
            let frames = obj.get("totalFrames").and_then(val_to_i64).unwrap_or(1);
            let dur = obj.get("duration").and_then(val_to_i64).unwrap_or(300);
            if frames > 1 {
                format!("{inline_sprite}#frames={frames}&dur={dur}")
            } else {
                inline_sprite
            }
        } else {
            first_valid_url(&obj, &["stickerUrl", "stickerWebpUrl", "thumb", "thumbUrl", "href"])
        };
        let thumb_url = if !inline_thumb.is_empty() {
            inline_thumb
        } else if let Some(id) = sid {
            format!("https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={id}&size=130")
        } else {
            String::new()
        };
        return ("[Sticker]".to_string(), thumb_url, String::new(), sid);
    }

    if matches!(msg_type, "chat.undo" | "chat.delete" | "chat.delete.everyone") {
        let label = if msg_type == "chat.undo" {
            "[Tin nhắn đã thu hồi]"
        } else {
            "[Tin nhắn đã xóa]"
        };
        return (label.to_string(), String::new(), String::new(), None);
    }

    let mut file_url = first_valid_url(
        &obj,
        &["hdUrl", "oriUrl", "href", "normalUrl", "thumb", "thumbUrl"],
    );
    let raw_thumb = match msg_type {
        "share.file" => first_valid_image_url(&obj, &["thumb", "thumbUrl"]),
        "chat.recommended" => first_valid_image_url(&obj, &["thumb", "thumbUrl", "hdThumb"]),
        _ => first_valid_image_url(
            &obj,
            &["thumb", "thumbUrl", "hdThumb", "normalUrl", "oriUrl", "href"],
        ),
    };
    let thumb_url = if msg_type == "chat.recommended" && !is_valid_image_url(&raw_thumb, &file_url) {
        String::new()
    } else {
        raw_thumb
    };
    if file_url.is_empty() {
        file_url = thumb_url.clone();
    }

    let duration_str = params_val
        .as_ref()
        .and_then(|p| p.get("duration"))
        .and_then(val_to_i64)
        .map(format_duration_ms)
        .unwrap_or_default();

    let text = match msg_type {
        "chat.photo" | "chat.doodle" => match title {
            Some(t) => format!("[Hình ảnh] {t}"),
            None => "[Hình ảnh]".to_string(),
        },
        "chat.gif" => match title {
            Some(t) => format!("[GIF] {t}"),
            None => "[GIF]".to_string(),
        },
        "chat.video.msg" | "chat.video.live.msg" => {
            let head = if duration_str.is_empty() {
                "[Video]".to_string()
            } else {
                format!("[Video • {duration_str}]")
            };
            match title {
                Some(t) => format!("{head} {t}"),
                None => head,
            }
        }
        "chat.voice" => {
            if duration_str.is_empty() {
                "[Tin nhắn thoại]".to_string()
            } else {
                format!("[Tin nhắn thoại • {duration_str}]")
            }
        }
        "share.file" => {
            let fsize = params_val
                .as_ref()
                .and_then(|p| p.get("fileSize").or_else(|| p.get("size")))
                .and_then(val_to_i64)
                .filter(|&v| v > 0)
                .map(|v| format_file_size(v as u64))
                .unwrap_or_default();
            match (title, fsize.is_empty()) {
                (Some(t), false) => format!("[File] {t} ({fsize})"),
                (Some(t), true) => format!("[File] {t}"),
                (None, false) => format!("[File đính kèm] ({fsize})"),
                (None, true) => "[File đính kèm]".to_string(),
            }
        }
        "chat.location.new" => {
            let lat = obj
                .get("lat")
                .or_else(|| obj.get("latitude"))
                .or_else(|| params_val.as_ref().and_then(|p| p.get("latitude").or_else(|| p.get("lat"))))
                .and_then(|v| v.as_f64());
            let lon = obj
                .get("lo")
                .or_else(|| obj.get("longitude"))
                .or_else(|| params_val.as_ref().and_then(|p| p.get("longitude").or_else(|| p.get("lo"))))
                .and_then(|v| v.as_f64());
            if let (Some(la), Some(lo)) = (lat, lon) {
                file_url = format!("https://maps.google.com/?q={la},{lo}");
            }
            match title {
                Some(t) => format!("[Vị trí] {t}"),
                None => "[Vị trí]".to_string(),
            }
        }
        "chat.recommended" => {
            let action = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
            if action.contains("call") {
                if action.contains("miss") {
                    "[Cuộc gọi nhỡ]".to_string()
                } else {
                    "[Cuộc gọi]".to_string()
                }
            } else if action.contains("user") || action.contains("phone") {
                match title {
                    Some(t) => format!("[Danh thiếp] {t}"),
                    None => "[Danh thiếp]".to_string(),
                }
            } else {
                let media_title = params_val
                    .as_ref()
                    .and_then(|p| p.get("mediaTitle").or_else(|| p.get("title")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let desc = obj
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                format_link_card_storage(title.unwrap_or(""), media_title, desc, &file_url)
            }
        }
        "chat.ecard" => match title {
            Some(t) => format!("[Thiệp chúc] {t}"),
            None => "[Thiệp chúc]".to_string(),
        },
        "group.poll" => match title {
            Some(t) => format!("[Bình chọn] {t}"),
            None => "[Bình chọn nhóm]".to_string(),
        },
        "chat.todo" => match title {
            Some(t) => format!("[Nhắc việc] {t}"),
            None => "[Nhắc việc]".to_string(),
        },
        _ => match title {
            Some(t) => format!("[{msg_type}] {t}"),
            None => format!("[{msg_type}]"),
        },
    };

    (text, thumb_url, file_url, None)
}

fn parse_syncmsg_info_control(data_obj: &Value) -> Option<SyncMsgInfo> {
    let url = data_obj.get("url").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let public_key = data_obj
        .get("public_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let encrypted_key = data_obj
        .get("encrypted_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if public_key.is_empty() {
        return None;
    }

    let db_info_val = match data_obj.get("db_info") {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
        Some(other) => other.clone(),
        None => Value::Null,
    };
    let db_format = db_info_val.get("db_format").and_then(val_to_i64).unwrap_or(0);
    let backup_db = db_info_val.get("backup_db");
    let origin_db = db_info_val.get("origin_db");
    let backup_total = backup_db.and_then(|x| x.get("msg_total")).and_then(val_to_i64).unwrap_or(0);
    let origin_total = origin_db.and_then(|x| x.get("msg_total")).and_then(val_to_i64).unwrap_or(0);
    let backup_thread = backup_db.and_then(|x| x.get("msg_thread")).and_then(val_to_i64).unwrap_or(0);
    let origin_thread = origin_db.and_then(|x| x.get("msg_thread")).and_then(val_to_i64).unwrap_or(0);
    let msg_total = if backup_total > 0 { backup_total } else { origin_total };
    let msg_thread = if backup_thread > 0 { backup_thread } else { origin_thread };

    let mut data_keys: Vec<String> = data_obj
        .as_object()
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    data_keys.sort();

    Some(SyncMsgInfo {
        raw_uid: data_obj.get("uid").map(val_to_str).unwrap_or_default(),
        url,
        checksum: data_obj
            .get("checksum_code")
            .or_else(|| data_obj.get("checksum"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        public_key,
        encrypted_key,
        db_format,
        msg_thread,
        msg_total,
        data_keys,
    })
}

fn parse_znoise_response(
    dec_val: &Value,
    plain_uids: &[u64],
    plain_gids: &[u64],
) -> Result<ZNoiseMap, String> {
    let mut out = ZNoiseMap::default();
    let inner = unwrap_zalo_json_layers(dec_val.clone());

    match inner.get("fids") {
        Some(Value::Array(arr)) => {
            if arr.len() != plain_uids.len() {
                return Err(format!(
                    "znoise fids len mismatch: expected {}, got {}",
                    plain_uids.len(),
                    arr.len()
                ));
            }
            for (plain, noise_val) in plain_uids.iter().zip(arr.iter()) {
                let noise = val_to_str(noise_val);
                let mapped = canonical_conv_id(&noise, false);
                if !mapped.is_empty() && mapped != "0" {
                    out.uid_map.insert(plain.to_string(), mapped);
                }
            }
        }
        Some(Value::Object(map)) => {
            for (plain, noise_val) in map {
                let noise = val_to_str(noise_val);
                let mapped = canonical_conv_id(&noise, false);
                if !mapped.is_empty() && mapped != "0" {
                    out.uid_map.insert(plain.clone(), mapped);
                }
            }
        }
        _ if !plain_uids.is_empty() => {
            return Err("znoise response missing fids".to_string());
        }
        _ => {}
    }

    match inner.get("gids") {
        Some(Value::Array(arr)) => {
            if arr.len() != plain_gids.len() {
                return Err(format!(
                    "znoise gids len mismatch: expected {}, got {}",
                    plain_gids.len(),
                    arr.len()
                ));
            }
            for (plain, noise_val) in plain_gids.iter().zip(arr.iter()) {
                let noise = val_to_str(noise_val);
                if !noise.is_empty() && noise != "0" {
                    let mapped = canonical_conv_id(&noise, true);
                    out.gid_map.insert(plain.to_string(), mapped);
                }
            }
        }
        Some(Value::Object(map)) => {
            for (plain, noise_val) in map {
                let noise = val_to_str(noise_val);
                if !noise.is_empty() && noise != "0" {
                    let mapped = canonical_conv_id(&noise, true);
                    out.gid_map.insert(plain.clone(), mapped);
                }
            }
        }
        _ if !plain_gids.is_empty() => {
            return Err("znoise response missing gids".to_string());
        }
        _ => {}
    }

    Ok(out)
}

#[derive(Debug)]
enum ZNoiseErr {
    Fatal(String),
    ChunkRetryable(String),
}

async fn fetch_znoise_single_request(
    http: &reqwest::Client,
    session: &SessionInfo,
    uid_slice: &[u64],
    gid_slice: &[u64],
) -> Result<ZNoiseMap, ZNoiseErr> {
    let mut req_obj = serde_json::Map::new();
    if !uid_slice.is_empty() {
        req_obj.insert("fids".to_string(), json!(uid_slice));
    }
    if !gid_slice.is_empty() {
        req_obj.insert("gids".to_string(), json!(gid_slice));
    }
    let payload_str = Value::Object(req_obj).to_string();
    let enc = session_encode_aes(&session.zpw_enk, &payload_str).map_err(ZNoiseErr::Fatal)?;
    let form_body = format!("params={}", utf8_percent_encode(&enc, NON_ALPHANUMERIC));
    let url = format!(
        "https://zwid.api.zalo.me/api/znoise?zpw_ver={API_VERSION}&zpw_type={API_TYPE}"
    );

    let resp = http
        .post(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form_body)
        .send()
        .await
        .map_err(|e| ZNoiseErr::Fatal(format!("znoise HTTP err: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(ZNoiseErr::Fatal(format!("znoise HTTP {status}")));
    }
    if !status.is_success() {
        return Err(ZNoiseErr::ChunkRetryable(format!("znoise HTTP {status}")));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| ZNoiseErr::Fatal(format!("znoise read err: {e}")))?;
    let root: Value = serde_json::from_str(&body)
        .map_err(|e| ZNoiseErr::ChunkRetryable(format!("znoise JSON err: {e}")))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        if ec == -101 || ec == -102 || ec == 401 || ec == 403 {
            return Err(ZNoiseErr::Fatal(format!("znoise auth error_code={ec}")));
        }
        return Err(ZNoiseErr::ChunkRetryable(format!("znoise error_code={ec}")));
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)
                .map_err(|e| ZNoiseErr::Fatal(format!("znoise decrypt err: {e}")))?;
            serde_json::from_str::<Value>(&dec).unwrap_or(Value::Null)
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };
    parse_znoise_response(&dec_val, uid_slice, gid_slice).map_err(ZNoiseErr::ChunkRetryable)
}

async fn fetch_znoise_map(
    http: &reqwest::Client,
    session: &SessionInfo,
    plain_uids: &[u64],
    plain_gids: &[u64],
) -> Result<ZNoiseMap, String> {
    let mut all_mapped = ZNoiseMap::default();
    let mut queue: std::collections::VecDeque<(Vec<u64>, Vec<u64>)> =
        std::collections::VecDeque::new();

    let mut uid_idx = 0usize;
    let mut gid_idx = 0usize;
    while uid_idx < plain_uids.len() || gid_idx < plain_gids.len() {
        let uid_end = (uid_idx + 500).min(plain_uids.len());
        let gid_end = (gid_idx + 500).min(plain_gids.len());
        let uid_slice = plain_uids[uid_idx..uid_end].to_vec();
        let gid_slice = plain_gids[gid_idx..gid_end].to_vec();
        uid_idx = uid_end;
        gid_idx = gid_end;
        if !uid_slice.is_empty() || !gid_slice.is_empty() {
            queue.push_back((uid_slice, gid_slice));
        }
    }

    let mut successes = 0usize;
    let mut consecutive_failures = 0usize;
    let mut skipped_singletons = 0usize;
    let mut last_err = String::new();

    while let Some((uids, gids)) = queue.pop_front() {
        if uids.is_empty() && gids.is_empty() {
            continue;
        }
        match fetch_znoise_single_request(http, session, &uids, &gids).await {
            Ok(batch_map) => {
                successes += 1;
                consecutive_failures = 0;
                all_mapped.uid_map.extend(batch_map.uid_map);
                all_mapped.gid_map.extend(batch_map.gid_map);
            }
            Err(ZNoiseErr::Fatal(e)) => return Err(e),
            Err(ZNoiseErr::ChunkRetryable(e)) => {
                last_err = e;
                consecutive_failures += 1;
                if successes == 0 && consecutive_failures >= 12 {
                    return Err(last_err);
                }
                if !uids.is_empty() && !gids.is_empty() {
                    queue.push_front((Vec::new(), gids));
                    queue.push_front((uids, Vec::new()));
                } else if uids.len() > 1 {
                    let mid = uids.len() / 2;
                    queue.push_front((uids[mid..].to_vec(), Vec::new()));
                    queue.push_front((uids[..mid].to_vec(), Vec::new()));
                } else if gids.len() > 1 {
                    let mid = gids.len() / 2;
                    queue.push_front((Vec::new(), gids[mid..].to_vec()));
                    queue.push_front((Vec::new(), gids[..mid].to_vec()));
                } else {
                    skipped_singletons += 1;
                }
            }
        }
    }

    if successes == 0 && (!plain_uids.is_empty() || !plain_gids.is_empty()) {
        return Err(if last_err.is_empty() {
            format!("znoise failed for {skipped_singletons} singletons")
        } else {
            last_err
        });
    }

    Ok(all_mapped)
}

async fn start_mobile_sync(
    ctx: &mut WorkerCtx,
    session: &SessionInfo,
    temp_key: String,
    is_auto: bool,
) {
    let keypair = match RsaSyncKeyPair::generate() {
        Ok(k) => Arc::new(k),
        Err(e) => {
            ctx.log(format!("[MOBILE-SYNC] RSA keygen failed: {e}"));
            ctx.emit(AppEvent::MobileSyncProgress {
                active: false,
                message: format!("Không tạo được khóa RSA đồng bộ: {e}"),
            });
            return;
        }
    };

    let pc_name = computer_name();
    let payload = json!({
        "pc_name": pc_name,
        "public_key": keypair.public_key_spki_b64,
        "from_seq_id": 0,
        "is_retry": 0,
        "min_seq_id": 0,
        "temp_key": temp_key,
        "imei": session.imei,
    });
    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(s) => s,
        Err(e) => {
            ctx.emit(AppEvent::MobileSyncProgress {
                active: false,
                message: format!("Lỗi mã hóa yêu cầu đồng bộ: {e}"),
            });
            return;
        }
    };

    ctx.mobile_sync = Some(ActiveMobileSync {
        keypair: keypair.clone(),
        pc_name: pc_name.clone(),
        cancelled: Arc::new(AtomicBool::new(false)),
    });

    let banner = if is_auto {
        "Đang tự động đồng bộ tin nhắn từ điện thoại sang LVZ...".to_string()
    } else {
        "Đã gửi yêu cầu — hãy mở Zalo trên điện thoại và bấm 'Đồng ý' đồng bộ...".to_string()
    };
    ctx.emit(AppEvent::MobileSyncProgress {
        active: true,
        message: banner,
    });

    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let url = format!("{domain}/api/message/pull_mobile_msg");
    let resp = ctx
        .http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", API_TYPE.to_string()),
            ("params", enc),
        ])
        .send()
        .await;

    match resp {
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            if !status.is_success() {
                ctx.log(format!("[MOBILE-SYNC] pull_mobile_msg HTTP {status}: {body}"));
                ctx.mobile_sync = None;
                ctx.emit(AppEvent::MobileSyncProgress {
                    active: false,
                    message: if is_auto {
                        String::new()
                    } else {
                        format!("Lỗi HTTP {status} khi gửi yêu cầu đồng bộ ĐT.")
                    },
                });
                return;
            }
            let root: Value = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(e) => {
                    ctx.log(format!("[MOBILE-SYNC] pull_mobile_msg non-JSON response: {e}"));
                    ctx.mobile_sync = None;
                    ctx.emit(AppEvent::MobileSyncProgress {
                        active: false,
                        message: if is_auto {
                            String::new()
                        } else {
                            format!("Phản hồi đồng bộ ĐT không hợp lệ: {e}")
                        },
                    });
                    return;
                }
            };
            let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
            if ec != 0 {
                let em = root
                    .get("error_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Unknown error");
                ctx.log(format!("[MOBILE-SYNC] pull_mobile_msg error_code={ec}: {em}"));
                ctx.mobile_sync = None;
                ctx.emit(AppEvent::MobileSyncProgress {
                    active: false,
                    message: if is_auto {
                        String::new()
                    } else {
                        format!("Không thể gửi yêu cầu đồng bộ ĐT (mã {ec}: {em}).")
                    },
                });
                return;
            }
            ctx.log(format!(
                "[MOBILE-SYNC] pull_mobile_msg accepted (auto={is_auto}, pc_name={pc_name})"
            ));
        }
        Err(e) => {
            ctx.log(format!("[MOBILE-SYNC] pull_mobile_msg HTTP err: {e}"));
            ctx.mobile_sync = None;
            ctx.emit(AppEvent::MobileSyncProgress {
                active: false,
                message: format!("Lỗi kết nối pull_mobile_msg: {e}"),
            });
        }
    }
}

async fn cancel_mobile_sync(ctx: &mut WorkerCtx, session: &SessionInfo) {
    let Some(active) = ctx.mobile_sync.take() else {
        ctx.emit(AppEvent::MobileSyncProgress {
            active: false,
            message: String::new(),
        });
        return;
    };
    active.cancelled.store(true, Ordering::Relaxed);
    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let payload = json!({
        "pc_name": active.pc_name,
        "public_key": active.keypair.public_key_spki_b64,
        "imei": session.imei,
    });
    if let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        let url = format!("{domain}/api/message/cancel_pull_mobile_msg");
        let _ = ctx
            .http
            .get(&url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .query(&[
                ("zpw_ver", API_VERSION.to_string()),
                ("zpw_type", API_TYPE.to_string()),
                ("params", enc),
            ])
            .send()
            .await;
    }
    ctx.log("[MOBILE-SYNC] Cancelled active mobile sync");
    ctx.emit(AppEvent::MobileSyncProgress {
        active: false,
        message: "Đã hủy đồng bộ từ điện thoại.".to_string(),
    });
}

async fn delete_snapshot_mobile_msg(
    http: &reqwest::Client,
    session: &SessionInfo,
    public_key: &str,
) {
    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let payload = json!({
        "public_key": public_key,
        "imei": session.imei,
    });
    if let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        let url = format!("{domain}/api/message/delete_snapshot_mobile_msg");
        let _ = http
            .get(&url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .query(&[
                ("zpw_ver", API_VERSION.to_string()),
                ("zpw_type", API_TYPE.to_string()),
                ("params", enc),
            ])
            .send()
            .await;
    }
}

enum BackupAttemptOutcome {
    Bytes(Vec<u8>),
    RetryHttp(reqwest::StatusCode),
    RetryNet(String),
    Fatal(String),
}

async fn wait_retry_or_cancel(wait_s: u64, cancelled: &AtomicBool) -> bool {
    let ticks = (wait_s * 4).max(1);
    for _ in 0..ticks {
        if cancelled.load(Ordering::Relaxed) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    cancelled.load(Ordering::Relaxed)
}

async fn download_backup_bytes(
    initial_url: &url::Url,
    cookie_jar: &reqwest::cookie::Jar,
    zpw_sek: &str,
    cancelled: &AtomicBool,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
) -> Result<Vec<u8>, String> {
    const RETRY_DELAYS_SECS: [u64; 3] = [3, 5, 8];
    const MAX_REDIRECTS: usize = 5;

    let backup_http = build_backup_download_client();
    let chat_cookie_url = url::Url::parse("https://chat.zalo.me/").ok();
    let wpa_cookie_url = url::Url::parse("https://wpa.chat.zalo.me/").ok();
    let max_attempts = RETRY_DELAYS_SECS.len() + 1;

    emit_log(
        event_tx,
        repaint,
        format!("[MOBILE-SYNC] Backup target: {}", safe_url_diag(initial_url)),
    );

    for attempt in 1..=max_attempts {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Đã hủy đồng bộ từ điện thoại.".to_string());
        }
        let mut current_url = initial_url.clone();
        let mut hops = 0usize;

        let outcome = loop {
            let attach_cookie = is_allowed_zalo_cookie_url(current_url.as_str());
            let mut req = backup_http.get(current_url.clone());
            let mut cookie_names = Vec::new();
            if attach_cookie {
                let jar_chat = chat_cookie_url
                    .as_ref()
                    .and_then(|u| cookie_jar.cookies(u))
                    .and_then(|v| v.to_str().ok().map(|s| s.to_string()));
                let jar_wpa = wpa_cookie_url
                    .as_ref()
                    .and_then(|u| cookie_jar.cookies(u))
                    .and_then(|v| v.to_str().ok().map(|s| s.to_string()));
                let jar_target = cookie_jar
                    .cookies(&current_url)
                    .and_then(|v| v.to_str().ok().map(|s| s.to_string()));
                let (cookie_hdr, names) =
                    build_backup_cookie_header(&[jar_chat, jar_wpa, jar_target], zpw_sek);
                cookie_names = names;
                if !cookie_hdr.is_empty() {
                    req = req.header(reqwest::header::COOKIE, cookie_hdr);
                }
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    break BackupAttemptOutcome::RetryNet(format!("Tải bản sao lưu thất bại: {e}"));
                }
            };

            if attach_cookie {
                let mut set_cookies = resp.headers().get_all(reqwest::header::SET_COOKIE).iter();
                cookie_jar.set_cookies(&mut set_cookies, &current_url);
            }

            let status = resp.status();
            if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    if hops >= MAX_REDIRECTS {
                        break BackupAttemptOutcome::Fatal(
                            "Quá nhiều chuyển hướng HTTP khi tải bản sao lưu.".to_string(),
                        );
                    }
                    let next_url = match resolve_redirect_url(&current_url, loc) {
                        Ok(u) => u,
                        Err(e) => break BackupAttemptOutcome::Fatal(e),
                    };
                    emit_log(
                        event_tx,
                        repaint,
                        format!(
                            "[MOBILE-SYNC] Redirect hop {}: {} -> {}",
                            hops + 1,
                            safe_url_diag(&current_url),
                            safe_url_diag(&next_url)
                        ),
                    );
                    current_url = next_url;
                    hops += 1;
                    continue;
                }
            }

            if status.is_success() {
                match resp.bytes().await {
                    Ok(b) => {
                        emit_log(
                            event_tx,
                            repaint,
                            format!(
                                "[MOBILE-SYNC] Backup download OK on attempt {attempt}/{max_attempts} ({}, hops={hops}, bytes={})",
                                safe_url_diag(&current_url),
                                b.len()
                            ),
                        );
                        break BackupAttemptOutcome::Bytes(b.to_vec());
                    }
                    Err(e) => {
                        break BackupAttemptOutcome::RetryNet(format!(
                            "Đọc dữ liệu sao lưu thất bại: {e}"
                        ));
                    }
                }
            }

            let hdrs_str = format_safe_response_headers(resp.headers());
            let err_body = resp.text().await.unwrap_or_default();
            let snippet: String = err_body
                .chars()
                .filter(|&c| c != '\r' && c != '\n')
                .take(200)
                .collect();
            emit_log(
                event_tx,
                repaint,
                format!(
                    "[MOBILE-SYNC] Attempt {attempt}/{max_attempts} HTTP {status} ({}, hops={hops}, cookies=[{}], hdrs=[{hdrs_str}]): {snippet}",
                    safe_url_diag(&current_url),
                    cookie_names.join(",")
                ),
            );
            if should_retry_backup_status(status) {
                break BackupAttemptOutcome::RetryHttp(status);
            }
            break BackupAttemptOutcome::Fatal(format!("Tải bản sao lưu lỗi HTTP {status}"));
        };

        match outcome {
            BackupAttemptOutcome::Bytes(bytes) => return Ok(bytes),
            BackupAttemptOutcome::Fatal(msg) => return Err(msg),
            BackupAttemptOutcome::RetryHttp(status) => {
                if attempt < max_attempts {
                    let wait_s = RETRY_DELAYS_SECS[attempt - 1];
                    let _ = event_tx.send(AppEvent::MobileSyncProgress {
                        active: true,
                        message: format!(
                            "Máy chủ chưa sẵn sàng tải bản sao lưu (HTTP {}), tự thử lại lần {}/{} sau {}s...",
                            status.as_u16(),
                            attempt + 1,
                            max_attempts,
                            wait_s
                        ),
                    });
                    (repaint)();
                    if wait_retry_or_cancel(wait_s, cancelled).await {
                        return Err("Đã hủy đồng bộ từ điện thoại.".to_string());
                    }
                } else {
                    return Err(format!("Tải bản sao lưu lỗi HTTP {status}"));
                }
            }
            BackupAttemptOutcome::RetryNet(msg) => {
                emit_log(
                    event_tx,
                    repaint,
                    format!("[MOBILE-SYNC] Attempt {attempt}/{max_attempts} {msg}"),
                );
                if attempt < max_attempts {
                    let wait_s = RETRY_DELAYS_SECS[attempt - 1];
                    let _ = event_tx.send(AppEvent::MobileSyncProgress {
                        active: true,
                        message: format!(
                            "Kết nối tải sao lưu gián đoạn, tự thử lại lần {}/{} sau {}s...",
                            attempt + 1,
                            max_attempts,
                            wait_s
                        ),
                    });
                    (repaint)();
                    if wait_retry_or_cancel(wait_s, cancelled).await {
                        return Err("Đã hủy đồng bộ từ điện thoại.".to_string());
                    }
                } else {
                    return Err(msg);
                }
            }
        }
    }

    Err("Tải bản sao lưu thất bại.".to_string())
}

fn handle_mobile_sync_backup_ready(
    ctx: &WorkerCtx,
    session: &SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    info: SyncMsgInfo,
) {
    let Some(active) = ctx.mobile_sync.as_ref() else {
        return;
    };
    if active.keypair.public_key_spki_b64 != info.public_key {
        ctx.log("[MOBILE-SYNC] Ignoring syncmsg_info with mismatched public_key");
        return;
    }

    let keypair = active.keypair.clone();
    let cancelled = active.cancelled.clone();
    let http = ctx.http.clone();
    let cookie_jar = ctx.cookie_jar.clone();
    let sess = session.clone();
    let storage = ctx.storage.clone();
    let active_conv_id = ctx.active_conv_id.clone();
    let event_tx = ctx.event_tx.clone();
    let repaint = ctx.repaint.clone();
    let itx = internal_tx.clone();

    emit_log(
        &event_tx,
        &repaint,
        format!(
            "[MOBILE-SYNC] syncmsg_info ready: format={}, threads={}, msgs={}, checksum={}, keys=[{}]",
            info.db_format,
            info.msg_thread,
            info.msg_total,
            info.checksum,
            info.data_keys.join(",")
        ),
    );

    tokio::spawn(async move {
        let finish_err = |msg: String| {
            emit_log(&event_tx, &repaint, format!("[MOBILE-SYNC] Error: {msg}"));
            let _ = event_tx.send(AppEvent::MobileSyncProgress {
                active: false,
                message: msg,
            });
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            (repaint)();
        };

        if info.url.is_empty() {
            delete_snapshot_mobile_msg(&http, &sess, &info.public_key).await;
            let _ = event_tx.send(AppEvent::MobileSyncProgress {
                active: false,
                message: "Điện thoại không trả về URL tải bản sao lưu.".to_string(),
            });
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            (repaint)();
            return;
        }
        let Ok(parsed_url) = url::Url::parse(&info.url) else {
            return finish_err("URL tải bản sao lưu không hợp lệ.".to_string());
        };
        if parsed_url.scheme() != "https" {
            return finish_err("Từ chối tải bản sao lưu qua kết nối không phải HTTPS.".to_string());
        }

        let _ = event_tx.send(AppEvent::MobileSyncProgress {
            active: true,
            message: format!(
                "Đang tải bản sao lưu ({} hội thoại / {} tin nhắn)...",
                info.msg_thread, info.msg_total
            ),
        });
        (repaint)();

        let enc_bytes = match download_backup_bytes(
            &parsed_url,
            &cookie_jar,
            &sess.zpw_sek,
            &cancelled,
            &event_tx,
            &repaint,
        )
        .await
        {
            Ok(b) => b,
            Err(e) => return finish_err(e),
        };
        let expected_md5 = info.checksum.trim().to_ascii_lowercase();
        if expected_md5.len() == 32 && expected_md5.bytes().all(|b| b.is_ascii_hexdigit()) {
            let actual_md5 = format!("{:x}", Md5::digest(&enc_bytes));
            if actual_md5 != expected_md5 {
                emit_log(
                    &event_tx,
                    &repaint,
                    format!(
                        "[MOBILE-SYNC] WARNING: Backup MD5 mismatch (expected={expected_md5}, actual={actual_md5})"
                    ),
                );
            } else {
                emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Backup MD5 checksum verified");
            }
        }
        emit_log(
            &event_tx,
            &repaint,
            format!("[MOBILE-SYNC] Downloaded {} bytes, decrypting...", enc_bytes.len()),
        );

        let _ = event_tx.send(AppEvent::MobileSyncProgress {
            active: true,
            message: "Đang giải mã & giải nén tin nhắn CrossDB...".to_string(),
        });
        (repaint)();

        let raw_aes_key = match keypair.decrypt_pkcs1(&info.encrypted_key) {
            Ok(k) => k,
            Err(e) => return finish_err(format!("Giải mã RSA encrypted_key thất bại: {e}")),
        };

        let db_format = info.db_format;
        let raw_rows_res = tokio::task::spawn_blocking(move || {
            if db_format == 0 {
                let db_bytes = decrypt_and_extract_v0(&enc_bytes, &raw_aes_key)?;
                drop(enc_bytes);
                let rows = extract_raw_rows_v0(&db_bytes)?;
                Ok::<_, String>((rows, None::<ExtractV1Stats>))
            } else {
                let files = decrypt_and_extract_v2(&enc_bytes, &raw_aes_key)?;
                drop(enc_bytes);
                let (rows, stats) = extract_raw_rows_v1_consuming(files)?;
                Ok::<_, String>((rows, Some(stats)))
            }
        })
        .await;

        let (raw_rows, v1_stats) = match raw_rows_res {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => return finish_err(format!("Giải nén CrossDB thất bại: {e}")),
            Err(e) => return finish_err(format!("Tác vụ giải mã lỗi: {e}")),
        };

        if let Some(st) = v1_stats {
            let err_suffix = match st.first_error {
                Some(ref e) => format!(", first_err={e}"),
                None => String::new(),
            };
            emit_log(
                &event_tx,
                &repaint,
                format!(
                    "[MOBILE-SYNC] V1 extracted: files={}, db={}, wal_hdr_patched={}, wal_companions={}, skip_non_db={}, skip_name={}, open_err={}, prep_err={}, rows={}{err_suffix}",
                    st.total_files,
                    st.db_files,
                    st.wal_header_patched,
                    st.wal_companions,
                    st.skipped_non_db,
                    st.skipped_bad_name,
                    st.open_errors,
                    st.prepare_errors,
                    raw_rows.len(),
                ),
            );
        }

        if raw_rows.is_empty() {
            delete_snapshot_mobile_msg(&http, &sess, &info.public_key).await;
            let _ = event_tx.send(AppEvent::MobileSyncProgress {
                active: false,
                message: "Không có tin nhắn hợp lệ trong gói sao lưu.".to_string(),
            });
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            (repaint)();
            return;
        }

        let mut uid_set = HashSet::new();
        let mut gid_set = HashSet::new();
        for row in &raw_rows {
            if let Ok(oid) = row.owner_plain_id.parse::<u64>() {
                if oid > 0 {
                    if row.is_group {
                        gid_set.insert(oid);
                    } else {
                        uid_set.insert(oid);
                    }
                }
            }
            if row.sender_plain_id != info.raw_uid && row.sender_plain_id != "0" {
                if let Ok(sid) = row.sender_plain_id.parse::<u64>() {
                    if sid > 0 {
                        uid_set.insert(sid);
                    }
                }
            }
        }
        let plain_uids: Vec<u64> = uid_set.into_iter().collect();
        let plain_gids: Vec<u64> = gid_set.into_iter().collect();

        let _ = event_tx.send(AppEvent::MobileSyncProgress {
            active: true,
            message: format!(
                "Đang ánh xạ ID & nhập {} tin nhắn từ điện thoại...",
                raw_rows.len()
            ),
        });
        (repaint)();

        let mut noise_map = match fetch_znoise_map(&http, &sess, &plain_uids, &plain_gids).await {
            Ok(m) => m,
            Err(e) => return finish_err(format!("Ánh xạ /api/znoise thất bại: {e}")),
        };
        if !info.raw_uid.is_empty() && !noise_map.uid_map.contains_key(&info.raw_uid) {
            let fallback_self_conv = if !sess.send2me_id.is_empty() {
                canonical_conv_id(&sess.send2me_id, false)
            } else {
                canonical_conv_id(&sess.uid, false)
            };
            noise_map.uid_map.insert(info.raw_uid.clone(), fallback_self_conv);
        }
        if !sess.send2me_id.is_empty() {
            let clean_s2m = canonical_conv_id(&sess.send2me_id, false);
            if !clean_s2m.is_empty() {
                noise_map
                    .uid_map
                    .entry(sess.send2me_id.clone())
                    .or_insert(clean_s2m);
            }
        }

        let self_noise_uid = canonical_conv_id(&sess.uid, false);
        let mut touched_convs: HashSet<String> = HashSet::new();
        let mut unknown_uid_set: HashSet<String> = HashSet::new();
        let mut sticker_set: HashSet<(String, String, i64)> = HashSet::new();
        let mut total_converted = 0usize;
        let mut total_unmapped_fallback = 0usize;
        let mut inserted = 0usize;

        for chunk in raw_rows.chunks(10_000) {
            let converted = convert_cross_msgs_to_chat_messages(
                chunk,
                &info.raw_uid,
                &self_noise_uid,
                &sess.display_name,
                &noise_map,
            );
            total_converted += converted.messages.len();
            total_unmapped_fallback += converted.unmapped_conv_fallback_msgs;

            let mut chunk_convs: HashSet<String> = HashSet::new();
            for m in &converted.messages {
                chunk_convs.insert(m.conv_id.clone());
                touched_convs.insert(m.conv_id.clone());
            }
            for u in converted.unknown_sender_uids {
                unknown_uid_set.insert(u);
            }
            for sref in converted.sticker_refs {
                sticker_set.insert(sref);
            }

            if let Ok(mut st) = storage.lock() {
                for cid in &chunk_convs {
                    let is_grp = cid.starts_with('g');
                    let pid = cid.trim_start_matches('g');
                    st.ensure_conversation_stub(cid, pid, is_grp);
                }
                inserted += st.insert_messages_batch(&converted.messages).unwrap_or(0);
            }
        }
        let znoise_uid_count = noise_map.uid_map.len();
        let znoise_gid_count = noise_map.gid_map.len();
        drop(raw_rows);
        drop(noise_map);

        emit_log(
            &event_tx,
            &repaint,
            format!(
                "[MOBILE-SYNC] Mapped znoise: uids={}, gids={}, converted={} msgs (unmapped_fallback={}) across {} convs",
                znoise_uid_count,
                znoise_gid_count,
                total_converted,
                total_unmapped_fallback,
                touched_convs.len(),
            ),
        );

        let mut unknown_uids: Vec<String> = unknown_uid_set.into_iter().collect();
        let mut unknown_gids = Vec::new();
        let sticker_refs: Vec<(String, String, i64)> = sticker_set.into_iter().collect();
        if let Ok(mut st) = storage.lock() {
            st.backfill_missing_sender_names();
            st.reconcile_conversation_timestamps();
            st.reconcile_unread_counts();
            st.prune_ghost_conversations();
            st.shrink_memory();

            for cid in &touched_convs {
                if let Some(conv) = st.get_conversation(cid) {
                    if conv.name.is_empty() || conv.name == conv.peer_id || conv.name == conv.id {
                        if conv.is_group {
                            unknown_gids.push(conv.peer_id);
                        } else {
                            unknown_uids.push(conv.peer_id);
                        }
                    }
                }
            }
            let cur_active = active_conv_id
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .map(|id| canonical_conv_id(&id, id.starts_with('g')));
            if let Ok(convs) = st.load_conversations() {
                if let Some(ref aid) = cur_active {
                    if touched_convs.contains(aid) {
                        if let Ok(msgs) = st.load_messages(aid, 500) {
                            let _ = event_tx.send(AppEvent::MessagesLoaded {
                                conv_id: aid.clone(),
                                messages: msgs,
                            });
                        }
                    }
                }
                let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
            }
        }

        if !unknown_uids.is_empty() {
            unknown_uids.sort();
            unknown_uids.dedup();
            let _ = itx.send(InternalMsg::UnknownUidsDiscovered(unknown_uids));
        }
        if !unknown_gids.is_empty() {
            unknown_gids.sort();
            unknown_gids.dedup();
            let _ = itx.send(InternalMsg::UnknownGroupsDiscovered(unknown_gids));
        }
        if !sticker_refs.is_empty() {
            let _ = itx.send(InternalMsg::StickersDiscovered(sticker_refs));
        }

        delete_snapshot_mobile_msg(&http, &sess, &info.public_key).await;
        emit_log(
            &event_tx,
            &repaint,
            format!(
                "[MOBILE-SYNC] Imported {inserted} msgs across {} conversations!",
                touched_convs.len()
            ),
        );
        let _ = event_tx.send(AppEvent::SyncStatusChanged(format!(
            "Đã đồng bộ {inserted} tin nhắn ĐT"
        )));
        let _ = event_tx.send(AppEvent::MobileSyncProgress {
            active: false,
            message: format!(
                "Đã đồng bộ thành công {inserted} tin nhắn từ điện thoại ({} hội thoại)!",
                touched_convs.len()
            ),
        });
        let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
        (repaint)();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::RgbaImage;

    #[test]
    fn ws_url_always_includes_zpw_ver_and_type() {
        let u0 = build_ws_url("wss://ws3-msg.chat.zalo.me", 1700000000123);
        assert_eq!(
            u0,
            "wss://ws3-msg.chat.zalo.me/?zpw_ver=698&zpw_type=30&t=1700000000123"
        );
        let u1 = build_ws_url("wss://msg1-wpa.chat.zalo.me/ws", 1700000000123);
        assert_eq!(
            u1,
            "wss://msg1-wpa.chat.zalo.me/ws?zpw_ver=698&zpw_type=30&t=1700000000123"
        );
        let u2 = build_ws_url("wss://msg1-wpa.chat.zalo.me/ws?n=1", 999);
        assert_eq!(
            u2,
            "wss://msg1-wpa.chat.zalo.me/ws?n=1&zpw_ver=698&zpw_type=30&t=999"
        );
    }

    #[test]
    fn multipart_file_body_contains_boundary_and_bytes() {
        let sample = b"\x89PNG\r\n\x1a\nhello";
        let (ct, body) = build_multipart_file_body("fileContent", "test.png", "image/png", sample);
        assert!(ct.starts_with("multipart/form-data; boundary=----ZaloNativeBoundary"));
        let boundary = ct.strip_prefix("multipart/form-data; boundary=").unwrap();
        let body_str = String::from_utf8_lossy(&body);
        assert!(body_str.contains(&format!("--{boundary}\r\n")));
        assert!(body_str.contains("name=\"fileContent\"; filename=\"test.png\""));
        assert!(body_str.contains("Content-Type: image/png"));
        assert!(body.windows(sample.len()).any(|w| w == sample));
        assert!(body_str.ends_with(&format!("--{boundary}--\r\n")));
    }

    #[test]
    fn parse_ws_msg_text_photo_and_seconds_ts() {
        let item = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": 555666777u64,
            "cliMsgId": "1700000000001",
            "msgType": "chat.photo",
            "content": r#"{"thumb":"https://example.com/thumb.jpg","href":"https://example.com/full.jpg","title":"Ảnh đẹp"}"#,
            "ts": 1700000000i64,
            "dName": "Tester"
        });
        let m = parse_ws_msg(&item, false, "1000000000000000001").expect("parse");
        assert_eq!(m.conv_id, "1000000000000000002");
        assert_eq!(m.msg_id, "555666777");
        assert_eq!(m.cli_msg_id, "1700000000001");
        assert_eq!(m.thumb_url, "https://example.com/thumb.jpg");
        assert_eq!(m.file_url, "https://example.com/full.jpg");
        assert_eq!(m.content, "[Hình ảnh] Ảnh đẹp");
        assert_eq!(m.timestamp_ms, 1_700_000_000_000);
        assert!(!m.is_self);

        let group_item = json!({
            "uidFrom": "0",
            "idTo": "88889999",
            "msgId": "111",
            "msgType": "webchat",
            "content": "Xin chào nhóm",
            "ts": 1_700_000_000_123i64
        });
        let gm = parse_ws_msg(&group_item, true, "1000000000000000001").expect("group parse");
        assert_eq!(gm.conv_id, "g88889999");
        assert!(gm.is_self);
        assert_eq!(gm.content, "Xin chào nhóm");
    }

    #[test]
    fn circular_avatar_masks_corners_transparent() {
        let solid = RgbaImage::from_pixel(100, 100, image::Rgba([255, 0, 0, 255]));
        let (w, h, rgba) = make_circular_avatar_rgba(DynamicImage::ImageRgba8(solid), 64);
        assert_eq!((w, h), (64, 64));
        assert_eq!(rgba.len(), 64 * 64 * 4);
        assert_eq!(rgba[3], 0);
        let center_alpha = rgba[(32 * 64 + 32) * 4 + 3];
        assert_eq!(center_alpha, 255);
    }

    #[test]
    fn parse_ws_msg_sticker_gif_video_voice_file_link_location() {
        let stk = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "901",
            "msgType": "chat.sticker",
            "content": {"id": 394, "catId": 14, "type": 7}
        });
        let (sm, sid) = parse_ws_msg_with_meta(&stk, false, "1000000000000000001").unwrap();
        assert_eq!(sid, Some(394));
        assert_eq!(sm.content, "[Sticker]");
        assert_eq!(
            sm.thumb_url,
            "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid=394&size=130"
        );
        assert!(sm.file_url.is_empty());

        let gif = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "902",
            "msgType": "chat.gif",
            "content": {"thumb": "https://cdn.example/gif_thumb.jpg", "href": "https://cdn.example/anim.gif"}
        });
        let gm = parse_ws_msg(&gif, false, "1000000000000000001").unwrap();
        assert_eq!(gm.content, "[GIF]");
        assert_eq!(gm.thumb_url, "https://cdn.example/gif_thumb.jpg");
        assert_eq!(gm.file_url, "https://cdn.example/anim.gif");

        let vid = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "903",
            "msgType": "chat.video.msg",
            "content": {"thumbUrl": "//cdn.example/vthumb.jpg", "oriUrl": "https://cdn.example/v.mp4", "params": "{\"duration\": 125000}"}
        });
        let vm = parse_ws_msg(&vid, false, "1000000000000000001").unwrap();
        assert_eq!(vm.content, "[Video • 2:05]");
        assert_eq!(vm.thumb_url, "https://cdn.example/vthumb.jpg");
        assert_eq!(vm.file_url, "https://cdn.example/v.mp4");

        let file_msg = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "904",
            "msgType": "share.file",
            "content": {"title": "report.pdf", "href": "https://files.example/report.pdf", "params": "{\"fileSize\": 2048}"}
        });
        let fm = parse_ws_msg(&file_msg, false, "1000000000000000001").unwrap();
        assert_eq!(fm.content, "[File] report.pdf (2.0 KB)");
        assert_eq!(fm.file_url, "https://files.example/report.pdf");

        let loc = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "905",
            "msgType": "chat.location.new",
            "content": {"title": "Saigon", "lat": 10.7769, "lo": 106.7009}
        });
        let lm = parse_ws_msg(&loc, false, "1000000000000000001").unwrap();
        assert_eq!(lm.content, "[Vị trí] Saigon");
        assert_eq!(lm.file_url, "https://maps.google.com/?q=10.7769,106.7009");
    }

    #[test]
    fn sprite_meta_and_resize_preserve_horizontal_strip() {
        let (base, frames, dur) =
            parse_sprite_meta("https://zalo-api.zadn.vn/api/emoticon/sprite?eid=394&size=130#frames=3&dur=300");
        assert_eq!(
            base,
            "https://zalo-api.zadn.vn/api/emoticon/sprite?eid=394&size=130"
        );
        assert_eq!(frames, 3);
        assert_eq!(dur, 300);

        let strip = RgbaImage::from_pixel(390, 130, image::Rgba([0, 200, 255, 255]));
        let (w, h, rgba) = resize_sprite_rgba(DynamicImage::ImageRgba8(strip), 3);
        assert_eq!((w, h), (390, 130));
        assert_eq!(rgba.len(), 390 * 130 * 4);
    }

    #[test]
    fn unread_marks_parses_double_encoded_json_string() {
        let wrapped = json!({
            "error_code": 0,
            "data": {
                "data": r#"{"convsGroup":[{"id":"2000000000000000001"}],"convsUser":[{"id":"1000000000000000002"}],"status":0}"#,
                "status": 0
            }
        });
        let ids = parse_unread_marks_value(&wrapped);
        assert_eq!(ids, vec!["g2000000000000000001", "1000000000000000002"]);
    }

    #[test]
    fn clear_unreads_extracts_stranger_and_group_threads() {
        let preload = json!({
            "data": {
                "clearUnreads": [
                    {"idTo": "1000000000000000003", "isGroup": 0, "lastMsgId": "5001"},
                    {"idTo": "2000000000000000001", "isGroup": 1, "lastMsgId": "6002"},
                    {"idTo": "1000000000000000003", "isGroup": 0, "lastMsgId": "5005"}
                ]
            }
        });
        let threads = parse_clear_unreads_threads(&preload);
        assert_eq!(
            threads,
            vec![
                ("1000000000000000003".to_string(), "1000000000000000003".to_string(), false),
                ("g2000000000000000001".to_string(), "2000000000000000001".to_string(), true),
            ]
        );

        let double_encoded_seen = json!({
            "error_code": 0,
            "data": r#"{"error_code":0,"data":{"clearUnreadInfo":[{"idTo":"1000000000000000004","isGroup":0,"lastMsgId":"9001"}]}}"#
        });
        let entries = parse_clear_unreads_entries(&double_encoded_seen);
        assert_eq!(
            entries,
            vec![(
                "1000000000000000004".to_string(),
                "1000000000000000004".to_string(),
                false,
                "9001".to_string()
            )]
        );
    }

    #[test]
    fn parse_mediastore_handles_file_link_photo_and_pagination() {
        let resp = json!({
            "error_code": 0,
            "data": {
                "items": [
                    {
                        "id": 271078272601i64,
                        "type": "file",
                        "file_name": "build.zip",
                        "file_size": 2048,
                        "src_url": "https://file.example/build.zip",
                        "owner_id": 222,
                        "owner_name": "Alice",
                        "created_time": 1700000000000i64,
                        "global_msg_id": 850001
                    },
                    {
                        "id": 271095301848i64,
                        "type": "link",
                        "title": "Rust Lang",
                        "src_url": "https://www.rust-lang.org",
                        "thumb_url": "//cdn.example/rust.jpg",
                        "owner_id": 111,
                        "owner_name": "Me",
                        "created_time": 1700000005000i64,
                        "global_msg_id": 850002
                    }
                ],
                "has_more": true,
                "last_id": "271095301848"
            }
        });
        let (msgs, last_id, has_more) = parse_mediastore_page(&resp, "g10", "111");
        assert!(has_more);
        assert_eq!(last_id.as_deref(), Some("271095301848"));
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].msg_type, "share.file");
        assert_eq!(msgs[0].content, "[File] build.zip (2.0 KB)");
        assert!(!msgs[0].is_self);
        assert_eq!(msgs[1].msg_type, "chat.recommended");
        assert_eq!(msgs[1].thumb_url, "https://cdn.example/rust.jpg");
        assert!(msgs[1].is_self);
    }

    #[test]
    fn build_queue_pull_uses_string_last_id_pre_ids_and_skips_none_ids() {
        let st = Arc::new(Mutex::new(Storage::open_in_memory().unwrap()));
        {
            let guard = st.lock().unwrap();
            guard.record_queue_cursor("510_1", "777").unwrap();
            guard.record_queue_cursor("510_1", "888").unwrap();
            guard.record_queue_cursor("518_0", "999").unwrap();
        }
        let bk = HashMap::new();
        let frames = build_queue_pull_frames(&st, &[(510, 1), (518, 0)], &bk);
        assert_eq!(frames.len(), 2);
        let (_, cmd0, _, body0) = ws_parse_header(&frames[0]).unwrap();
        assert_eq!(cmd0, 510);
        let v0: Value = serde_json::from_slice(body0).unwrap();
        assert_eq!(v0["lastId"], json!("888"));
        assert_eq!(v0["preIds"], json!(["888", "777"]));

        let (_, cmd1, _, body1) = ws_parse_header(&frames[1]).unwrap();
        assert_eq!(cmd1, 518);
        let v1: Value = serde_json::from_slice(body1).unwrap();
        assert_eq!(v1["lastId"], json!(1));
        assert_eq!(v1["preIds"], json!([]));
    }

    #[test]
    fn parse_znoise_and_syncmsg_info_handle_uids_gids_and_db_info() {
        let zresp = json!({
            "error_code": 0,
            "data": {
                "fids": ["7001", "8888"],
                "gids": ["9002", "g9003"]
            }
        });
        let map = parse_znoise_response(&zresp, &[11, 22], &[33, 44]).unwrap();
        assert_eq!(map.uid_map.get("11").map(String::as_str), Some("7001"));
        assert_eq!(map.uid_map.get("22").map(String::as_str), Some("8888"));
        assert_eq!(map.gid_map.get("33").map(String::as_str), Some("g9002"));
        assert_eq!(map.gid_map.get("44").map(String::as_str), Some("g9003"));

        let sync_data = json!({
            "uid": 123456,
            "url": "https://files.example/bak.enc",
            "checksum_code": "abcd",
            "public_key": "PUBKEY_B64",
            "encrypted_key": "ENC_B64",
            "db_info": r#"{"db_format":1,"backup_db":{"msg_thread":12,"msg_total":340}}"#
        });
        let info = parse_syncmsg_info_control(&sync_data).expect("syncmsg_info parses");
        assert_eq!(info.raw_uid, "123456");
        assert_eq!(info.db_format, 1);
        assert_eq!(info.msg_thread, 12);
        assert_eq!(info.msg_total, 340);
        assert_eq!(info.checksum, "abcd");
    }

    #[test]
    fn parse_znoise_rejects_mismatched_lengths() {
        let zresp = json!({
            "error_code": 0,
            "data": {
                "fids": ["7001"],
                "gids": []
            }
        });
        let err = parse_znoise_response(&zresp, &[11, 22], &[]).unwrap_err();
        assert!(err.contains("mismatch"), "got: {err}");
    }

    #[test]
    fn format_duration_ms_rounds_cleanly() {
        assert_eq!(format_duration_ms(0), "");
        assert_eq!(format_duration_ms(499), "0:01");
        assert_eq!(format_duration_ms(500), "0:01");
        assert_eq!(format_duration_ms(1_499), "0:01");
        assert_eq!(format_duration_ms(1_500), "0:02");
        assert_eq!(format_duration_ms(65_400), "1:05");
        assert_eq!(format_duration_ms(65_600), "1:06");
    }

    #[test]
    fn is_allowed_zalo_cookie_url_restricts_to_zalo_https() {
        assert!(is_allowed_zalo_cookie_url("https://f21-zpc.zdn.vn/backup.enc"));
        assert!(is_allowed_zalo_cookie_url("https://files.chat.zalo.me/x"));
        assert!(is_allowed_zalo_cookie_url("https://bkpc2mb.zaloapp.com/download?x=1"));
        assert!(is_allowed_zalo_cookie_url("https://api.zaloapp.com/v1"));
        assert!(is_allowed_zalo_cookie_url("https://cloud.zbox.vn/x"));
        assert!(!is_allowed_zalo_cookie_url("http://f21-zpc.zdn.vn/backup.enc"));
        assert!(!is_allowed_zalo_cookie_url("http://bkpc2mb.zaloapp.com/x"));
        assert!(!is_allowed_zalo_cookie_url("https://evil.example/backup.enc"));
        assert!(!is_allowed_zalo_cookie_url("https://zalo.me.evil.com/backup.enc"));
        assert!(!is_allowed_zalo_cookie_url("https://zaloapp.com.evil.com/x"));
    }

    #[test]
    fn multipart_header_strips_crlf_injection() {
        let (_ct, body) = build_multipart_file_body(
            "fileContent",
            "evil\"\r\nX-Injected: 1\nnext.png",
            "image/png",
            b"abc",
        );
        let head = String::from_utf8_lossy(&body);
        let first_lines: Vec<&str> = head.lines().take(3).collect();
        assert_eq!(first_lines.len(), 3);
        assert!(first_lines[1].starts_with("Content-Disposition: form-data;"));
        assert!(first_lines[1].contains("filename=\"evil___X-Injected: 1_next.png\""));
        assert_eq!(first_lines[2], "Content-Type: image/png");
    }

    #[test]
    fn parse_rich_content_never_uses_webpage_or_file_href_as_thumb() {
        let link_msg = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9501",
            "msgType": "chat.recommended",
            "content": {"title": "Post", "href": "https://x.com/user/status/123456"}
        });
        let parsed_link = parse_ws_msg(&link_msg, false, "1000000000000000001").unwrap();
        assert_eq!(parsed_link.thumb_url, "");
        assert_eq!(parsed_link.file_url, "https://x.com/user/status/123456");

        let file_msg = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9502",
            "msgType": "share.file",
            "content": {"title": "archive.bin", "href": "https://file-stal-14.dlfl.vn/gr/abc"}
        });
        let parsed_file = parse_ws_msg(&file_msg, false, "1000000000000000001").unwrap();
        assert_eq!(parsed_file.thumb_url, "");
        assert_eq!(parsed_file.file_url, "https://file-stal-14.dlfl.vn/gr/abc");
    }

    #[test]
    fn parse_rich_content_prefers_non_jxl_thumb_over_jxl() {
        let photo_msg = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9503",
            "msgType": "chat.photo",
            "content": {
                "thumb": "https://photo-stal-13.zdn.vn/gr/jxl/123/img.jxl",
                "normalUrl": "https://photo-stal-13.zdn.vn/gr/123/img.jpg"
            }
        });
        let parsed = parse_ws_msg(&photo_msg, false, "1000000000000000001").unwrap();
        assert_eq!(parsed.thumb_url, "https://photo-stal-13.zdn.vn/gr/123/img.jpg");
        assert_eq!(
            jxl_fallback_candidates("https://photo-stal-13.zdn.vn/gr/jxl/123/img.jxl")
                .first()
                .map(String::as_str),
            Some("https://photo-stal-13.zdn.vn/gr/jpg/123/img.jpg")
        );
        assert_eq!(
            jxl_fallback_candidates("https://photo-stal-13.zdn.vn/gr/jxl/123/img.jxl?v=1"),
            vec![
                "https://photo-stal-13.zdn.vn/gr/jpg/123/img.jpg?v=1".to_string(),
                "https://photo-stal-13.zdn.vn/gr/123/img.jpg?v=1".to_string(),
            ]
        );
    }

    #[test]
    fn build_backup_cookie_header_merges_and_deduplicates_zpw_sek() {
        let jar1 = Some("zpsid=abc123; zpw_sek=stale; foo=bar".to_string());
        let jar2 = Some("foo=baz; extra=1".to_string());
        let (hdr, names) = build_backup_cookie_header(&[jar1, None, jar2], "fresh_sek");
        assert_eq!(hdr, "zpsid=abc123; zpw_sek=fresh_sek; foo=baz; extra=1");
        assert_eq!(names, vec!["zpsid", "zpw_sek", "foo", "extra"]);
    }

    #[test]
    fn safe_url_diag_redacts_query_values_and_long_tokens() {
        let u = url::Url::parse(
            "https://trans-bin.zaloapp.com/download/a1b2c3d4e5f60718293a4b5c6d7e8f90/file.bin?token=SECRET_XYZ&id=99&token=DUP",
        )
        .unwrap();
        let diag = safe_url_diag(&u);
        assert_eq!(
            diag,
            "host=trans-bin.zaloapp.com path=/download/<tok> segs=3 qkeys=[id,token]"
        );
        assert!(!diag.contains("SECRET_XYZ"));
        assert!(!diag.contains("a1b2c3d4"));
    }

    #[test]
    fn resolve_redirect_url_blocks_http_downgrade_and_resolves_relative() {
        let base = url::Url::parse("https://trans-bin.zaloapp.com/v1/item").unwrap();
        let rel = resolve_redirect_url(&base, "/cdn/part2?k=1").unwrap();
        assert_eq!(rel.as_str(), "https://trans-bin.zaloapp.com/cdn/part2?k=1");
        assert!(resolve_redirect_url(&base, "http://f21-zpc.zdn.vn/file.bin").is_err());
        assert!(resolve_redirect_url(&base, "   ").is_err());
    }

    #[test]
    fn should_retry_backup_status_matches_transient_and_404() {
        assert!(should_retry_backup_status(reqwest::StatusCode::NOT_FOUND));
        assert!(should_retry_backup_status(reqwest::StatusCode::REQUEST_TIMEOUT));
        assert!(should_retry_backup_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(should_retry_backup_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(!should_retry_backup_status(reqwest::StatusCode::UNAUTHORIZED));
        assert!(!should_retry_backup_status(reqwest::StatusCode::FORBIDDEN));
    }

    #[test]
    fn parse_rich_content_formats_recommended_link_cleanly_with_params_media_title() {
        let raw = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9510",
            "msgType": "chat.recommended",
            "content": {
                "action": "recommened.link",
                "title": "https://x.com/example/status/42",
                "href": "https://x.com/example/status/42",
                "description": "Line 1 body\n\n\n\nLine 2 body",
                "thumb": "https://x.com/example/status/42",
                "params": r#"{"mediaTitle":"Cool Thread on X","src":"x.com"}"#
            }
        });
        let m = parse_ws_msg(&raw, false, "1000000000000000001").unwrap();
        assert_eq!(m.thumb_url, "");
        assert_eq!(m.file_url, "https://x.com/example/status/42");
        assert!(!m.content.contains("[Liên kết]"));
        assert!(!m.content.contains("https://x.com/example/status/42"));
        assert!(m.content.contains("Cool Thread on X"));
        assert!(m.content.contains("Line 1 body\n\nLine 2 body"));
    }

    #[test]
    fn extract_html_meta_parses_og_title_desc_and_image_safely() {
        let html = r#"<html><head>
            <title>Fallback &amp; Title</title>
            <meta property="og:title" content="OpenGraph &quot;Title&quot;">
            <meta name="description" content="Summary text &lt;beta&gt;">
            <meta property="og:image" content="/assets/preview.png">
        </head></html>"#;
        let base = url::Url::parse("https://example.com/post/1").unwrap();
        let (title, desc, img) = parse_html_meta(html, &base);
        assert_eq!(title, "OpenGraph \"Title\"");
        assert_eq!(desc, "Summary text <beta>");
        assert_eq!(img, "https://example.com/assets/preview.png");
    }

    #[test]
    fn asyncfile_upload_and_msg_payloads_match_zalo_26_11_20() {
        let dm_up = build_asyncfile_upload_params(
            "1000000000000000002",
            false,
            "report.pdf",
            1_796_637_301_000,
            512_001,
            3,
            2,
            "test-imei-1",
        );
        assert_eq!(dm_up["toid"], "1000000000000000002");
        assert!(dm_up.get("grid").is_none());
        assert_eq!(dm_up["clientId"], 1_796_637_301_000i64);
        assert_eq!(dm_up["totalSize"], 512_001u64);
        assert_eq!(dm_up["totalChunk"], 3);
        assert_eq!(dm_up["chunkId"], 2);
        assert_eq!(dm_up["fileName"], "report.pdf");
        assert_eq!(dm_up["imei"], "test-imei-1");

        let grp_up = build_asyncfile_upload_params(
            "g9876543210",
            true,
            "archive.tar.gz",
            1_796_637_302_000,
            1024,
            1,
            1,
            "test-imei-1",
        );
        assert_eq!(grp_up["grid"], "9876543210");
        assert!(grp_up.get("toid").is_none());

        assert_eq!(zalo_file_extension("report.pdf"), "pdf");
        assert_eq!(zalo_file_extension("archive.tar.gz"), "gz");
        assert_eq!(zalo_file_extension("noext"), "");
        assert_eq!(zalo_file_extension("foo.1234567"), "");

        let file_id_num = json!(44556677i64);
        let dm_msg = build_asyncfile_msg_params(
            "1000000000000000002",
            false,
            &file_id_num,
            "https://f21-zpc.zdn.vn/doc/44556677/report.pdf",
            "0123456789abcdef0123456789abcdef",
            "report.pdf",
            512_001,
            1_796_637_301_000,
            "test-imei-1",
        );
        assert_eq!(dm_msg["fileId"], 44556677i64);
        assert_eq!(dm_msg["fileUrl"], "https://f21-zpc.zdn.vn/doc/44556677/report.pdf");
        assert_eq!(dm_msg["checksum"], "0123456789abcdef0123456789abcdef");
        assert_eq!(dm_msg["checksumSha"], "");
        assert_eq!(dm_msg["extension"], "pdf");
        assert_eq!(dm_msg["totalSize"], 512_001u64);
        assert_eq!(dm_msg["fileName"], "report.pdf");
        assert_eq!(dm_msg["clientId"], 1_796_637_301_000i64);
        assert_eq!(dm_msg["fType"], 1);
        assert_eq!(dm_msg["ttl"], 0);
        assert_eq!(dm_msg["zsource"], -1);
        assert_eq!(dm_msg["toid"], "1000000000000000002");
        assert_eq!(dm_msg["imei"], "test-imei-1");
        assert!(dm_msg.get("grid").is_none());

        let grp_msg = build_asyncfile_msg_params(
            "g9876543210",
            true,
            &file_id_num,
            "https://f21-zpc.zdn.vn/doc/44556677/report.pdf",
            "0123456789abcdef0123456789abcdef",
            "report.pdf",
            512_001,
            1_796_637_301_000,
            "test-imei-1",
        );
        assert_eq!(grp_msg["grid"], "9876543210");
        assert!(grp_msg.get("toid").is_none());
        assert!(grp_msg.get("imei").is_none());
        assert!(grp_msg.get("visibility").is_none());
    }

    #[test]
    fn parse_asyncfile_chunk_response_handles_ok_finished_duplicate_and_errors() {
        let enk = B64.encode([7u8; 32]);
        let session = SessionInfo {
            uid: "1".to_string(),
            dkey: String::new(),
            display_name: "U".to_string(),
            phone_number: String::new(),
            self_avatar_url: String::new(),
            send2me_id: String::new(),
            imei: "imei-x".to_string(),
            zpw_sek: "sek".to_string(),
            zpw_enk: enk.clone(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
        };

        let ok_inner = json!({
            "error_code": 0,
            "error_message": "Successful.",
            "data": {"fileId": 99887766i64, "finished": 1}
        });
        let ok_outer = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &ok_inner.to_string()).unwrap()
        });
        let parsed_ok = parse_asyncfile_chunk_response(&session, &ok_outer.to_string()).unwrap();
        assert!(!parsed_ok.is_duplicate);
        assert!(parsed_ok.finished);
        assert_eq!(parsed_ok.file_id_str, "99887766");
        assert_eq!(parsed_ok.url, "");

        let dup_inner = json!({
            "error_code": 1,
            "error_message": "Duplicate",
            "data": {"fileId": "99887766", "url": "https://f21-zpc.zdn.vn/doc/a/report.pdf"}
        });
        let dup_outer = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &dup_inner.to_string()).unwrap()
        });
        let parsed_dup = parse_asyncfile_chunk_response(&session, &dup_outer.to_string()).unwrap();
        assert!(parsed_dup.is_duplicate);
        assert_eq!(parsed_dup.file_id_str, "99887766");
        assert_eq!(parsed_dup.url, "https://f21-zpc.zdn.vn/doc/a/report.pdf");

        let bad_inner = json!({
            "error_code": 212,
            "error_message": "File size exceed"
        });
        let bad_outer = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &bad_inner.to_string()).unwrap()
        });
        let err = parse_asyncfile_chunk_response(&session, &bad_outer.to_string())
            .err()
            .expect("must reject non-0/1 inner error_code");
        assert!(err.contains("212"));
    }

    #[test]
    fn extract_file_done_event_and_waiter_hub_work_in_both_orders() {
        let ctrl_item = json!({"controlId": "1"});
        let content_val = json!({
            "act_type": "file_done",
            "fileId": 55443322i64,
            "data": r#"{"url":"https://f22-zpc.zdn.vn/gr/55443322/note.txt"}"#
        });
        let data_obj = json!({"url": "https://f22-zpc.zdn.vn/gr/55443322/note.txt"});
        let (fid, url) = extract_file_done_event(&ctrl_item, &content_val, &data_obj)
            .expect("file_done must extract fileId and url");
        assert_eq!(fid, "55443322");
        assert_eq!(url, "https://f22-zpc.zdn.vn/gr/55443322/note.txt");

        let hub = AsyncFileWaiterHub::default();
        // Order 1: complete arrives BEFORE subscribe
        hub.complete("early-id", "https://cdn.example/early.bin");
        assert_eq!(
            hub.subscribe("early-id").expect("already completed"),
            "https://cdn.example/early.bin"
        );

        // Order 2: subscribe registers BEFORE complete arrives
        let mut rx = hub.subscribe("late-id").expect_err("must wait for completion");
        hub.complete("late-id", "https://cdn.example/late.bin");
        assert_eq!(
            rx.try_recv().expect("oneshot woke immediately"),
            "https://cdn.example/late.bin"
        );
    }

    #[test]
    fn pin_unread_delete_and_phone_lookup_payloads_match_zalo_26_11_20() {
        let pin_dm = build_pin_conversation_payload("1000000000000000002", false, true);
        assert_eq!(pin_dm["actionType"], 1);
        assert_eq!(pin_dm["conversations"][0], "u1000000000000000002");

        let unpin_grp = build_pin_conversation_payload("g987654321", true, false);
        assert_eq!(unpin_grp["actionType"], 2);
        assert_eq!(unpin_grp["conversations"][0], "g987654321");

        let (ep_add, add_p) = build_unread_mark_payload(
            "g987654321",
            true,
            true,
            "111",
            "1000000000000000002",
            1_796_637_301_000,
            "imei-z",
        );
        assert_eq!(ep_add, "/api/conv/addUnreadMark");
        let add_inner: Value = serde_json::from_str(add_p["param"].as_str().unwrap()).unwrap();
        assert_eq!(add_inner["convsGroup"][0]["id"], "987654321");
        assert_eq!(add_inner["convsGroup"][0]["cliMsgId"], "111");

        let (ep_rem, rem_p) = build_unread_mark_payload(
            "1000000000000000002",
            false,
            false,
            "0",
            "0",
            1_796_637_301_000,
            "imei-z",
        );
        assert_eq!(ep_rem, "/api/conv/removeUnreadMark");
        let rem_inner: Value = serde_json::from_str(rem_p["param"].as_str().unwrap()).unwrap();
        assert_eq!(rem_inner["convsUser"][0], "1000000000000000002");

        let sample_msg = ChatMessage {
            msg_id: "88888".to_string(),
            cli_msg_id: "77777".to_string(),
            conv_id: "1000000000000000002".to_string(),
            sender_id: "1000000000000000002".to_string(),
            sender_name: "Peer".to_string(),
            content: "hi".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        };
        let (del_ep, del_p) = build_delete_message_payload(
            "1000000000000000001",
            "1000000000000000002",
            false,
            &sample_msg,
            99999,
            "imei-z",
        );
        assert_eq!(del_ep, "/api/message/delete");
        assert_eq!(del_p["onlyMe"], 1);
        assert_eq!(del_p["msgs"][0]["destId"], "1000000000000000001");

        let (gdel_ep, gdel_p) = build_delete_message_payload(
            "1000000000000000001",
            "g987654321",
            true,
            &sample_msg,
            99999,
            "imei-z",
        );
        assert_eq!(gdel_ep, "/api/group/deletemsg");
        assert_eq!(gdel_p["grid"], "987654321");

        assert_eq!(normalize_vn_phone("0912 345-678"), "84912345678");
        assert_eq!(normalize_vn_phone("+84912345678"), "84912345678");

        let gjson = json!({
            "creatorId": "111",
            "adminIds": ["222"],
            "totalMember": 3,
            "currentMems": [
                {"id": "333", "dName": "Charlie"},
                {"id": "111", "dName": "Alice"},
                {"id": "222", "dName": "Bob"}
            ]
        });
        let (total, mems) = parse_group_members_response(&gjson);
        assert_eq!(total, 3);
        assert_eq!(mems[0].uid, "111");
        assert_eq!(mems[0].role, "Trưởng nhóm");
        assert_eq!(mems[1].uid, "222");
        assert_eq!(mems[1].role, "Phó nhóm");
        assert_eq!(mems[2].uid, "333");
        assert_eq!(mems[2].role, "Thành viên");
    }

    #[test]
    fn parse_znoise_response_canonicalizes_u_prefixed_fids_and_preserves_gids() {
        let arr_resp = json!({
            "fids": ["u1000000000000000002", "1000000000000000003", "0"],
            "gids": ["987654321", "g888888888"]
        });
        let map_arr = parse_znoise_response(&arr_resp, &[2, 3, 9], &[4, 5]).unwrap();
        assert_eq!(
            map_arr.uid_map.get("2").map(String::as_str),
            Some("1000000000000000002")
        );
        assert_eq!(
            map_arr.uid_map.get("3").map(String::as_str),
            Some("1000000000000000003")
        );
        assert!(!map_arr.uid_map.contains_key("9"));
        assert_eq!(
            map_arr.gid_map.get("4").map(String::as_str),
            Some("g987654321")
        );
        assert_eq!(
            map_arr.gid_map.get("5").map(String::as_str),
            Some("g888888888")
        );

        let obj_resp = json!({
            "fids": { "10": "u2000000000000000010" },
            "gids": { "20": "7777777" }
        });
        let map_obj = parse_znoise_response(&obj_resp, &[10], &[20]).unwrap();
        assert_eq!(
            map_obj.uid_map.get("10").map(String::as_str),
            Some("2000000000000000010")
        );
        assert_eq!(
            map_obj.gid_map.get("20").map(String::as_str),
            Some("g7777777")
        );
    }

    #[test]
    fn parse_ws_msg_with_meta_canonicalizes_u_prefixed_dm_and_preserves_group_prefix() {
        let dm = json!({
            "uidFrom": "u1000000000000000002",
            "idTo": "u1000000000000000001",
            "msgType": "webchat",
            "content": "hello",
            "msgId": "501",
            "cliMsgId": "601",
            "ts": "1700000000000"
        });
        let (dm_msg, _) = parse_ws_msg_with_meta(&dm, false, "1000000000000000001").unwrap();
        assert_eq!(dm_msg.conv_id, "1000000000000000002");
        assert_eq!(dm_msg.sender_id, "1000000000000000002");
        assert!(!dm_msg.is_self);

        let grp = json!({
            "uidFrom": "u1000000000000000003",
            "idTo": "999888777666",
            "msgType": "webchat",
            "content": "hi group",
            "msgId": "502",
            "cliMsgId": "602",
            "ts": "1700000000001"
        });
        let (grp_msg, _) = parse_ws_msg_with_meta(&grp, true, "1000000000000000001").unwrap();
        assert_eq!(grp_msg.conv_id, "g999888777666");
        assert_eq!(grp_msg.sender_id, "1000000000000000003");
        assert!(!grp_msg.is_self);
    }

    #[test]
    fn jxl_magic_detection_and_bidirectional_candidates_cover_cdn_variants() {
        assert!(is_jxl_bytes(&[0xFF, 0x0A, 0x30, 0x54]));
        assert!(is_jxl_bytes(b"\x00\x00\x00\x0CJXL \r\n\x87\nrest"));
        assert!(!is_jxl_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(!is_jxl_bytes(&[0xFF]));

        assert_eq!(
            jpg_to_jxl_fallback("https://photo-stal-2.zdn.vn/gr/jpg/hash1/tok.jpg?w=480"),
            Some("https://photo-stal-2.zdn.vn/gr/jxl/hash1/tok.jxl?w=480".to_string())
        );
        assert_eq!(
            jpg_to_jxl_fallback("https://photo-stal-2.zdn.vn/gr/hash1/tok.jpg"),
            None
        );

        assert_eq!(
            image_fetch_candidates("https://photo-stal-2.zdn.vn/gr/jxl/h/tok.jxl?v=1"),
            vec![
                "https://photo-stal-2.zdn.vn/gr/jpg/h/tok.jpg?v=1".to_string(),
                "https://photo-stal-2.zdn.vn/gr/jxl/h/tok.jxl?v=1".to_string(),
                "https://photo-stal-2.zdn.vn/gr/h/tok.jpg?v=1".to_string(),
            ]
        );
        assert_eq!(
            image_fetch_candidates("https://photo-stal-2.zdn.vn/gr/jpg/h/tok.jpg"),
            vec![
                "https://photo-stal-2.zdn.vn/gr/jpg/h/tok.jpg".to_string(),
                "https://photo-stal-2.zdn.vn/gr/jxl/h/tok.jxl".to_string(),
            ]
        );
        assert_eq!(
            image_fetch_candidates("https://cdn.example/img.png"),
            vec!["https://cdn.example/img.png".to_string()]
        );
    }

    #[test]
    fn decode_image_bytes_handles_png_and_minimal_jxl_codestream() {
        let mut png_bytes = Vec::new();
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            2,
            2,
            image::Rgba([12, 34, 56, 255]),
        ));
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let decoded_png = decode_image_bytes(&png_bytes).expect("png decode succeeds");
        assert_eq!(decoded_png.width(), 2);
        assert_eq!(decoded_png.height(), 2);

        const MINIMAL_JXL: &[u8] = &[
            0xff, 0x0a, 0x30, 0x54, 0x10, 0x09, 0x08, 0x06, 0x01, 0x00, 0x78, 0x00, 0x4b, 0x38,
            0x41, 0x3c, 0xb6, 0x3a, 0x51, 0xfe, 0x00, 0x47, 0x1e, 0xa0, 0x85, 0xb8, 0x27, 0x1a,
            0x48, 0x45, 0x84, 0x1b, 0x71, 0x4f, 0xa8, 0x3e, 0x8e, 0x30, 0x03, 0x92, 0x84, 0x01,
        ];
        let decoded_jxl = decode_image_bytes(MINIMAL_JXL).expect("jxl codestream decode succeeds");
        assert!(decoded_jxl.width() > 0 && decoded_jxl.height() > 0);
    }

    #[ignore]
    #[test]
    fn probe_jxl_dir_from_env() {
        let Some(dir) = std::env::var_os("LVZ_PROBE_JXL_DIR").filter(|v| !v.is_empty()) else {
            return;
        };
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir).expect("read LVZ_PROBE_JXL_DIR") {
            let path = entry.unwrap().path();
            if path.is_file() {
                let bytes = std::fs::read(&path).expect("read sample");
                let img = decode_image_bytes(&bytes)
                    .unwrap_or_else(|e| panic!("decode failed for {}: {e}", path.display()));
                assert!(img.width() > 0 && img.height() > 0);
                println!("DECODED_SAMPLE {}: {}x{}", path.file_name().unwrap().to_string_lossy(), img.width(), img.height());
                count += 1;
            }
        }
        assert!(count > 0, "no files found in LVZ_PROBE_JXL_DIR");
    }
}
