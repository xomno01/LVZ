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

use crate::ai_bridge::{
    build_configure_rpc, discover_latest_ai_addon, download_and_install_ai_addon,
    find_adjacent_ai_addon_exe, format_zalo_messages_for_ai, load_ai_settings, locate_ai_addon_exe,
    save_ai_settings, AiBridge, AiBridgeEvent,
};
use crate::call_bridge::{
    build_init_payload, build_make_call_payload, build_voicecall_signal_request,
    prepare_voip_control_payload, ActiveCallTracker, CallBridge, CallBridgeEvent, CallPartner,
    GroupCallInfo,
};
use crate::config::{
    board_topic_type, cli_msg_type,
    ws_cmd::{self, NONE_IDS_QUEUES},
    ws_sub, API_VERSION, AUTH_DOMAIN, DEFAULT_CHAT_DOMAIN, DEFAULT_CONVERSATION_DOMAIN,
    DEFAULT_FILE_DOMAIN, DEFAULT_FRIEND_DOMAIN, DEFAULT_GROUP_BOARD_DOMAIN,
    DEFAULT_GROUP_CLOUD_DOMAIN, DEFAULT_GROUP_DOMAIN, DEFAULT_LABEL_DOMAIN,
    DEFAULT_MEDIA_STORE_DOMAIN, DEFAULT_MEDIA_STORE_SEND2ME_DOMAIN, DEFAULT_PROFILE_DOMAIN,
    DEFAULT_REACTION_DOMAIN, DEFAULT_STICKER_DOMAIN, DEFAULT_VOICE_CALL_DOMAIN,
    LVZ_PUBLIC_USER_AGENT, USER_AGENT,
};
use crate::crypto::{
    get_sign_key, random_hex, session_decode_aes, session_encode_aes, ws_build_frame,
    ws_decrypt_and_decompress, ws_parse_header, ParamsEncryptor,
};
use crate::mobile_sync::{
    convert_cross_msgs_to_chat_messages, decrypt_and_extract_v0, decrypt_and_extract_v2,
    extract_raw_rows_v0, extract_raw_rows_v1_consuming, ExtractV1Stats, RsaSyncKeyPair,
    ZNoiseMap,
};
use crate::models::{
    AiAddonAssetInfo, AiAddonSettings, AiChatMode, AiFileAction, AiMessageRecord, AppEvent,
    AuthPhase, ChatMessage, ConvMediaKind, Conversation, GroupMemberItem, LoginClientMode,
    NotificationCategory, PhoneLookupUser, PinStatusSnapshot, PinnedMessage, QrData, SessionInfo,
    StickerItem, UiCommand, WsStatus,
};
use crate::pin_lock::{
    format_timeout_label, preset_index_for_secs, protect_pin_record_b64, remaining_cooldown_secs,
    setup_or_change_pin, to_status_snapshot, unprotect_pin_record_b64, verify_pin_attempt,
    AUTO_LOCK_PRESET_SECS, DEFAULT_AUTO_LOCK_SECS, PinStoredRecord,
};
use crate::storage::{canonical_conv_id, compare_zalo_msg_id, Storage};
use crate::url_guard::{is_blocked_ssrf_ip, is_safe_http_url};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use image::{
    imageops::FilterType, metadata::Orientation, DynamicImage, ImageBuffer, ImageDecoder,
    ImageFormat, ImageReader, Limits, Luma,
};
use jxl_oxide::integration::JxlDecoder;
use md5::{Digest, Md5};
use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};
use qrcode::{Color as QrColor, QrCode};
use reqwest::cookie::CookieStore;
use serde_json::{json, Value};
use std::collections::{hash_map::Entry, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);
static LAST_CLIENT_ID: AtomicU64 = AtomicU64::new(0);
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

fn gen_req_id() -> u64 {
    NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed)
}

fn gen_client_id() -> i64 {
    let now = now_ms().max(1) as u64;
    let mut prev = LAST_CLIENT_ID.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST_CLIENT_ID.compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Relaxed)
        {
            Ok(_) => return next as i64,
            Err(actual) => prev = actual,
        }
    }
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

pub fn build_ws_url_with_type(base_ws: &str, ts_ms: i64, api_type: u32) -> String {
    if let Ok(mut u) = url::Url::parse(base_ws) {
        if u.path().is_empty() {
            u.set_path("/");
        }
        u.query_pairs_mut()
            .append_pair("zpw_ver", &API_VERSION.to_string())
            .append_pair("zpw_type", &api_type.to_string())
            .append_pair("t", &ts_ms.to_string());
        return u.to_string();
    }
    let sep = if base_ws.contains('?') { "&" } else { "?" };
    format!("{base_ws}{sep}zpw_ver={API_VERSION}&zpw_type={api_type}&t={ts_ms}")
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

fn val_to_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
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

fn same_canonical_url(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (url::Url::parse(a.trim()), url::Url::parse(b.trim())) else {
        return a.trim() == b.trim();
    };
    ua.scheme().eq_ignore_ascii_case(ub.scheme())
        && ua
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            == ub
                .host_str()
                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        && ua.port_or_known_default() == ub.port_or_known_default()
        && ua.path().trim_end_matches('/') == ub.path().trim_end_matches('/')
}

pub fn is_valid_image_url(raw: &str, exclude_href: &str) -> bool {
    let Some(norm) = normalize_media_url(raw) else {
        return false;
    };
    if !crate::url_guard::is_valid_image_url(&norm) {
        return false;
    }
    let ex_raw = exclude_href.trim();
    if !ex_raw.is_empty() {
        let ex = normalize_media_url(ex_raw).unwrap_or_else(|| ex_raw.to_string());
        if norm == ex || same_canonical_url(&norm, &ex) {
            return false;
        }
    }
    true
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

struct PublicFetchResponse {
    final_url: url::Url,
    content_type: Option<String>,
    bytes: Vec<u8>,
}

#[derive(Debug)]
enum BoundedFetchErr {
    Transport { host: String, msg: String },
    HttpStatus(reqwest::StatusCode),
    Other(String),
}

impl BoundedFetchErr {
    fn into_string(self) -> String {
        match self {
            Self::Transport { msg, .. } | Self::Other(msg) => msg,
            Self::HttpStatus(st) => format!("HTTP {st}"),
        }
    }
}

async fn read_response_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    cancelled: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(format!("Response exceeds {max_bytes} byte limit"));
    }
    let init_cap = resp
        .content_length()
        .map(|n| (n as usize).min(max_bytes).min(256 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(init_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Stream read err: {e}"))?
    {
        if cancelled.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("Đã hủy tải xuống.".to_string());
        }
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("Response exceeds {max_bytes} byte limit"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_response_prefix(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(max_bytes.min(32 * 1024));
    while out.len() < max_bytes {
        match resp
            .chunk()
            .await
            .map_err(|e| format!("Stream read err: {e}"))?
        {
            Some(chunk) => {
                let remaining = max_bytes - out.len();
                let take = chunk.len().min(remaining);
                out.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(out)
}

struct SsrfSafeDnsResolver;

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        Box::pin(async move {
            if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Blocked localhost destination",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            if let Ok(ip) = host.parse::<IpAddr>() {
                if is_blocked_ssrf_ip(ip) {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "Blocked non-public IP address",
                    )) as Box<dyn std::error::Error + Send + Sync>);
                }
                let addrs: reqwest::dns::Addrs = Box::new(std::iter::once(SocketAddr::new(ip, 0)));
                return Ok(addrs);
            }
            let lookup = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((host.as_str(), 0)),
            )
            .await
            .map_err(|_| {
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "DNS lookup timed out",
                )) as Box<dyn std::error::Error + Send + Sync>
            })?
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;

            let addrs: Vec<SocketAddr> = lookup.collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "DNS resolved no addresses",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            if addrs.iter().any(|addr| is_blocked_ssrf_ip(addr.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Blocked non-public resolved IP",
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

async fn validate_public_url_dns(parsed: &url::Url) -> Result<Vec<SocketAddr>, BoundedFetchErr> {
    let host_label = parsed
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if !is_safe_http_url(parsed.as_str()) {
        return Err(BoundedFetchErr::Other("Invalid or unsafe HTTP URL".to_string()));
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    match parsed.host() {
        Some(url::Host::Ipv4(v4)) => {
            if is_blocked_ssrf_ip(IpAddr::V4(v4)) {
                return Err(BoundedFetchErr::Other(
                    "Blocked non-public IPv4 address".to_string(),
                ));
            }
            Ok(Vec::new())
        }
        Some(url::Host::Ipv6(v6)) => {
            if is_blocked_ssrf_ip(IpAddr::V6(v6)) {
                return Err(BoundedFetchErr::Other(
                    "Blocked non-public IPv6 address".to_string(),
                ));
            }
            Ok(Vec::new())
        }
        Some(url::Host::Domain(domain)) => {
            let low = domain.trim_end_matches('.').to_ascii_lowercase();
            if low.is_empty() || low == "localhost" || low.ends_with(".localhost") {
                return Err(BoundedFetchErr::Other(
                    "Blocked localhost destination".to_string(),
                ));
            }
            let lookup = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((domain, port)),
            )
            .await
            .map_err(|_| BoundedFetchErr::Transport {
                host: host_label.clone(),
                msg: "DNS lookup timed out".to_string(),
            })?
            .map_err(|e| BoundedFetchErr::Transport {
                host: host_label.clone(),
                msg: format!("DNS lookup failed: {e}"),
            })?;

            let addrs: Vec<SocketAddr> = lookup.collect();
            if addrs.is_empty() {
                return Err(BoundedFetchErr::Transport {
                    host: host_label,
                    msg: "DNS resolved no addresses".to_string(),
                });
            }
            for addr in &addrs {
                if is_blocked_ssrf_ip(addr.ip()) {
                    return Err(BoundedFetchErr::Other(
                        "Blocked non-public resolved IP".to_string(),
                    ));
                }
            }
            Ok(addrs)
        }
        None => Err(BoundedFetchErr::Other("Missing URL host".to_string())),
    }
}

async fn fetch_bounded_public_bytes_with_meta(
    client: &reqwest::Client,
    raw_url: &str,
    max_bytes: usize,
    max_hops: usize,
    allow_truncate: bool,
    timeout: Duration,
    content_type_check: fn(Option<&str>) -> Result<(), String>,
) -> Result<PublicFetchResponse, BoundedFetchErr> {
    let trimmed = raw_url.trim();
    if !is_safe_http_url(trimmed) {
        return Err(BoundedFetchErr::Other("Invalid or unsafe HTTP URL".to_string()));
    }
    let mut current = url::Url::parse(trimmed)
        .map_err(|e| BoundedFetchErr::Other(format!("URL parse err: {e}")))?;

    for hop in 0..=max_hops {
        let _ = validate_public_url_dns(&current).await?;
        let host_label = current
            .host_str()
            .unwrap_or("")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let resp = client
            .get(current.clone())
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() {
                    BoundedFetchErr::Transport {
                        host: host_label.clone(),
                        msg: format!("HTTP connect err: {e}"),
                    }
                } else {
                    BoundedFetchErr::Other(format!("HTTP err: {e}"))
                }
            })?;

        let status = resp.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop >= max_hops {
                return Err(BoundedFetchErr::Other("Too many HTTP redirects".to_string()));
            }
            let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Err(BoundedFetchErr::Other(
                    "Redirect missing Location header".to_string(),
                ));
            };
            let next = current
                .join(loc)
                .map_err(|e| BoundedFetchErr::Other(format!("Invalid redirect URL: {e}")))?;
            if !is_safe_http_url(next.as_str()) {
                return Err(BoundedFetchErr::Other(
                    "Blocked unsafe redirect URL".to_string(),
                ));
            }
            current = next;
            continue;
        }

        if !status.is_success() {
            return Err(BoundedFetchErr::HttpStatus(status));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        content_type_check(content_type.as_deref()).map_err(BoundedFetchErr::Other)?;

        let bytes = if allow_truncate {
            read_response_prefix(resp, max_bytes)
                .await
                .map_err(BoundedFetchErr::Other)?
        } else {
            read_response_bounded(resp, max_bytes, None)
                .await
                .map_err(BoundedFetchErr::Other)?
        };
        return Ok(PublicFetchResponse {
            final_url: current,
            content_type,
            bytes,
        });
    }

    Err(BoundedFetchErr::Other("Too many HTTP redirects".to_string()))
}

async fn fetch_bounded_public_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    max_hops: usize,
) -> Result<Vec<u8>, String> {
    fetch_bounded_public_bytes_with_meta(
        client,
        url,
        max_bytes,
        max_hops,
        false,
        Duration::from_secs(15),
        |_| Ok(()),
    )
    .await
    .map(|r| r.bytes)
    .map_err(BoundedFetchErr::into_string)
}

fn require_html_content_type(ct_opt: Option<&str>) -> Result<(), String> {
    if ct_opt.is_some_and(|ct| ct.to_ascii_lowercase().contains("html")) {
        Ok(())
    } else {
        Err("non-html content-type".to_string())
    }
}

async fn fetch_link_preview_meta(
    safe_public_http: &reqwest::Client,
    raw_url: &str,
) -> (String, String, String, String) {
    let Ok(parsed) = url::Url::parse(raw_url.trim()) else {
        return (String::new(), String::new(), String::new(), String::new());
    };
    let host = parsed.host_str().unwrap_or("").to_string();
    if !is_safe_http_url(parsed.as_str()) {
        return (host, String::new(), String::new(), String::new());
    }

    let Ok(fetched) = fetch_bounded_public_bytes_with_meta(
        safe_public_http,
        parsed.as_str(),
        256 * 1024,
        5,
        true,
        Duration::from_secs(4),
        require_html_content_type,
    )
    .await
    else {
        return (host, String::new(), String::new(), String::new());
    };

    let html = String::from_utf8_lossy(&fetched.bytes);
    let (title, desc, thumb) = parse_html_meta(&html, &fetched.final_url);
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

fn build_zalo_http_client() -> (reqwest::Client, Arc<reqwest::cookie::Jar>) {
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
        .pool_idle_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60));
    let http = apply_env_root_cert(client_builder)
        .build()
        .expect("reqwest client build");
    (http, cookie_jar)
}

/// Hardened HTTP client for all non-Zalo public URLs (link previews, third-party thumbnails,
/// forwarded third-party media, OSM tiles, Nominatim): NO cookies, NO Zalo Origin/Referer,
/// NO system proxy bypass, atomic SSRF-safe DNS resolution, NO automatic redirects.
fn build_safe_public_http_client() -> reqwest::Client {
    let mut pub_headers = reqwest::header::HeaderMap::new();
    pub_headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(LVZ_PUBLIC_USER_AGENT),
    );
    apply_env_root_cert(
        reqwest::Client::builder()
            .default_headers(pub_headers)
            .no_proxy()
            .dns_resolver(Arc::new(SsrfSafeDnsResolver))
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(20))
            .tcp_keepalive(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(20)),
    )
    .build()
    .expect("safe public reqwest client build")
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
        .pool_idle_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300));
    apply_env_root_cert(builder)
        .build()
        .expect("backup reqwest client build")
}

/// Hardened backup download client for non-Zalo redirect hops: disables proxies and pins
/// validated public IP addresses (plus `SsrfSafeDnsResolver` defense-in-depth).
fn build_backup_public_hop_client(pin_domain: Option<(&str, &[SocketAddr])>) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(USER_AGENT),
    );
    let mut builder = reqwest::Client::builder()
        .default_headers(headers)
        .no_proxy()
        .dns_resolver(Arc::new(SsrfSafeDnsResolver))
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300));
    if let Some((domain, addrs)) = pin_domain {
        if !addrs.is_empty() {
            builder = builder.resolve_to_addrs(domain, addrs);
        }
    }
    apply_env_root_cert(builder)
        .build()
        .expect("backup public reqwest client build")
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
    stopped: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    shutdown_sent: AtomicBool,
}

impl WorkerHandle {
    #[cfg(test)]
    pub fn new_for_test(tx: mpsc::UnboundedSender<UiCommand>) -> Self {
        Self {
            tx,
            stopped: Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new())),
            shutdown_sent: AtomicBool::new(false),
        }
    }

    pub fn shutdown_and_wait(&self) {
        if !self.shutdown_sent.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(UiCommand::Shutdown);
        }
        let (lock, cvar) = &*self.stopped;
        let Ok(mut done) = lock.lock() else {
            return;
        };
        if *done {
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(3500);
        while !*done {
            let remain = deadline.saturating_duration_since(std::time::Instant::now());
            if remain.is_zero() {
                break;
            }
            match cvar.wait_timeout(done, remain) {
                Ok((guard, timeout_res)) => {
                    done = guard;
                    if timeout_res.timed_out() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.shutdown_and_wait();
    }
}

struct WorkerStopGuard(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Drop for WorkerStopGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
}

pub fn spawn_worker(
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint_fn: Arc<dyn Fn() + Send + Sync>,
) -> WorkerHandle {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let stopped = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let stopped_worker = Arc::clone(&stopped);
    std::thread::spawn(move || {
        let _stop_guard = WorkerStopGuard(stopped_worker);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .expect("Tokio runtime init failed");
        rt.block_on(worker_main(cmd_rx, event_tx, repaint_fn));
    });
    WorkerHandle {
        tx: cmd_tx,
        stopped,
        shutdown_sent: AtomicBool::new(false),
    }
}

const MAX_AVATAR_DISK_CACHE_BYTES: u64 = 120 * 1024 * 1024;
const MAX_BACKUP_DOWNLOAD_BYTES: usize = 512 * 1024 * 1024;

struct ActiveMobileSync {
    keypair: Arc<RsaSyncKeyPair>,
    pc_name: String,
    cancelled: Arc<AtomicBool>,
    started: bool,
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
    fn clear(&self) {
        let mut st = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        st.completed.clear();
        st.completed_order.clear();
        st.waiters.clear();
    }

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

#[derive(Default)]
struct StickerCacheState {
    items: HashMap<i64, StickerItem>,
    order: VecDeque<i64>,
    failed: HashMap<i64, std::time::Instant>,
}

impl StickerCacheState {
    const MAX_ITEMS: usize = 2000;
    const MAX_FAILED: usize = 1000;
    const NEG_TTL: Duration = Duration::from_secs(300);

    fn get(&self, sid: i64) -> Option<StickerItem> {
        self.items.get(&sid).cloned()
    }

    fn is_neg_cached(&self, sid: i64) -> bool {
        self.failed
            .get(&sid)
            .is_some_and(|t| t.elapsed() < Self::NEG_TTL)
    }

    fn insert(&mut self, item: StickerItem) {
        let sid = item.id;
        self.failed.remove(&sid);
        if !self.items.contains_key(&sid) {
            self.order.push_back(sid);
        }
        self.items.insert(sid, item);
        while self.order.len() > Self::MAX_ITEMS {
            if let Some(old) = self.order.pop_front() {
                self.items.remove(&old);
            }
        }
    }

    fn mark_failed(&mut self, sid: i64) {
        if self.failed.len() >= Self::MAX_FAILED {
            let ttl = Self::NEG_TTL;
            self.failed.retain(|_, t| t.elapsed() < ttl);
            if self.failed.len() >= Self::MAX_FAILED {
                self.failed.clear();
            }
        }
        self.failed.insert(sid, std::time::Instant::now());
    }

    fn clear(&mut self) {
        self.items.clear();
        self.order.clear();
        self.failed.clear();
    }
}

#[derive(Default)]
struct ResolveTracker {
    uids_inflight: HashSet<String>,
    uids_cooldown: HashMap<String, std::time::Instant>,
    groups_inflight: HashSet<String>,
    groups_cooldown: HashMap<String, std::time::Instant>,
}

impl ResolveTracker {
    const COOLDOWN_TTL: Duration = Duration::from_secs(60);
    const MAX_COOLDOWN: usize = 2000;

    fn filter_and_mark_uids(&mut self, uids: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for raw in uids {
            let uid = canonical_conv_id(&raw, false);
            if uid.is_empty() || uid == "0" {
                continue;
            }
            if self.uids_inflight.contains(&uid) {
                continue;
            }
            if self
                .uids_cooldown
                .get(&uid)
                .is_some_and(|t| t.elapsed() < Self::COOLDOWN_TTL)
            {
                continue;
            }
            self.uids_inflight.insert(uid.clone());
            out.push(uid);
        }
        out
    }

    fn finish_uids(&mut self, uids: &[String]) {
        if self.uids_cooldown.len() > Self::MAX_COOLDOWN {
            let ttl = Self::COOLDOWN_TTL;
            self.uids_cooldown.retain(|_, t| t.elapsed() < ttl);
        }
        let now = std::time::Instant::now();
        for u in uids {
            self.uids_inflight.remove(u);
            self.uids_cooldown.insert(u.clone(), now);
        }
    }

    fn filter_and_mark_groups(&mut self, gids: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for raw in gids {
            let gid = raw.trim().trim_start_matches('g').to_string();
            if gid.is_empty() || gid == "0" {
                continue;
            }
            if self.groups_inflight.contains(&gid) {
                continue;
            }
            if self
                .groups_cooldown
                .get(&gid)
                .is_some_and(|t| t.elapsed() < Self::COOLDOWN_TTL)
            {
                continue;
            }
            self.groups_inflight.insert(gid.clone());
            out.push(gid);
        }
        out
    }

    fn finish_group(&mut self, gid: &str) {
        if self.groups_cooldown.len() > Self::MAX_COOLDOWN {
            let ttl = Self::COOLDOWN_TTL;
            self.groups_cooldown.retain(|_, t| t.elapsed() < ttl);
        }
        self.groups_inflight.remove(gid);
        self.groups_cooldown
            .insert(gid.to_string(), std::time::Instant::now());
    }

    fn clear(&mut self) {
        self.uids_inflight.clear();
        self.uids_cooldown.clear();
        self.groups_inflight.clear();
        self.groups_cooldown.clear();
    }
}

struct AtomicFlagGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct InflightKeyGuard {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for InflightKeyGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.set.lock() {
            guard.remove(&self.key);
        }
    }
}

struct FullImageWaiterGuard {
    map: Arc<Mutex<HashMap<String, Vec<String>>>>,
    key: String,
    armed: bool,
    deps: WorkerDeps,
}

impl FullImageWaiterGuard {
    fn take_waiters(&mut self) -> Vec<String> {
        self.armed = false;
        let Ok(mut map) = self.map.lock() else {
            return Vec::new();
        };
        map.remove(&self.key).unwrap_or_default()
    }
}

impl Drop for FullImageWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let waiters = if let Ok(mut map) = self.map.lock() {
            map.remove(&self.key).unwrap_or_default()
        } else {
            Vec::new()
        };
        for w in waiters {
            self.deps.emit(AppEvent::FullImageFailed {
                url: w,
                error: "Tải ảnh đầy đủ bị hủy.".to_string(),
            });
        }
    }
}

fn with_read_only_storage<T>(
    fallback: &Arc<Mutex<Storage>>,
    f: impl FnOnce(&Storage) -> T,
) -> Option<T> {
    if let Ok(ro) = Storage::open_read_only() {
        return Some(f(&ro));
    }
    fallback.lock().ok().map(|st| f(&st))
}

fn redact_notify_user_if_locked(locked: bool, title: String, body: String) -> (String, String) {
    if locked {
        (
            "LVZ (Đang khóa)".to_string(),
            "Có tin nhắn mới — mở khóa PIN để xem chi tiết.".to_string(),
        )
    } else {
        (title, body)
    }
}

fn redact_event_if_locked(locked: bool, mut ev: AppEvent) -> AppEvent {
    if locked {
        if let AppEvent::NotifyUser { title, body, .. } = &mut ev {
            let (redacted_title, redacted_body) =
                redact_notify_user_if_locked(true, std::mem::take(title), std::mem::take(body));
            *title = redacted_title;
            *body = redacted_body;
        }
    }
    ev
}

#[derive(Clone)]
struct WorkerDeps {
    http: reqwest::Client,
    safe_public_http: reqwest::Client,
    cookie_jar: Arc<reqwest::cookie::Jar>,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    img_sem: Arc<Semaphore>,
    img_inflight: Arc<Mutex<HashSet<String>>>,
    full_img_waiters: Arc<Mutex<HashMap<String, Vec<String>>>>,
    sticker_sem: Arc<Semaphore>,
    sticker_cache: Arc<Mutex<StickerCacheState>>,
    resolve_tracker: Arc<Mutex<ResolveTracker>>,
    async_files: Arc<AsyncFileWaiterHub>,
    active_conv_id: Arc<Mutex<Option<String>>>,
    latest_global_search_req_id: Arc<AtomicU64>,
    session_epoch: Arc<AtomicU64>,
    captured_epoch: u64,
    pin_locked: Arc<AtomicBool>,
}

impl WorkerDeps {
    fn is_current_session(&self) -> bool {
        self.session_epoch.load(Ordering::Acquire) == self.captured_epoch
    }

    fn emit(&self, ev: AppEvent) {
        let ev = redact_event_if_locked(self.pin_locked.load(Ordering::Acquire), ev);
        let _ = self.event_tx.send(ev);
        (self.repaint)();
    }

    fn emit_if_current(&self, ev: AppEvent) {
        if self.is_current_session() {
            self.emit(ev);
        }
    }

    fn log(&self, line: impl AsRef<str>) {
        emit_log(&self.event_tx, &self.repaint, line);
    }
}

struct VoiceCallSignalJob {
    deps: WorkerDeps,
    session: SessionInfo,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    command: i64,
    data: Value,
    forward_recv_signal: bool,
    exempt_session_abort: bool,
    retry_transient: bool,
    done_tx: Option<oneshot::Sender<()>>,
}

struct WorkerCtx {
    http: reqwest::Client,
    safe_public_http: reqwest::Client,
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
    full_img_waiters: Arc<Mutex<HashMap<String, Vec<String>>>>,
    sticker_sem: Arc<Semaphore>,
    sticker_cache: Arc<Mutex<StickerCacheState>>,
    resolve_tracker: Arc<Mutex<ResolveTracker>>,
    mobile_sync: Option<ActiveMobileSync>,
    last_auto_transfer_ts: i64,
    hist_cooldown: HashMap<String, std::time::Instant>,
    async_files: Arc<AsyncFileWaiterHub>,
    active_conv_id: Arc<Mutex<Option<String>>>,
    latest_global_search_req_id: Arc<AtomicU64>,
    session_epoch: Arc<AtomicU64>,
    sync_in_flight: Arc<AtomicBool>,
    in_offline_retry: bool,
    call_bridge: CallBridge,
    active_call: ActiveCallTracker,
    call_signal_tx: mpsc::UnboundedSender<VoiceCallSignalJob>,
    update_http_api: reqwest::Client,
    update_http_dl: reqwest::Client,
    update_check_inflight: Arc<AtomicBool>,
    update_download_inflight: Arc<AtomicBool>,
    update_download_cancel: Option<Arc<AtomicBool>>,
    ai_bridge: AiBridge,
    ai_settings: AiAddonSettings,
    ai_addon_exe: Option<PathBuf>,
    ai_addon_asset: Option<AiAddonAssetInfo>,
    ai_addon_check_inflight: Arc<AtomicBool>,
    ai_addon_dl_inflight: Arc<AtomicBool>,
    ai_addon_dl_cancel: Option<Arc<AtomicBool>>,
    ai_active_streaming: HashMap<u64, AiMessageRecord>,
    ai_model_req_id: u64,
    pin_record: Option<PinStoredRecord>,
    pin_corrupt_locked: bool,
    pin_recovery_qr_pending: bool,
    pin_recovery_expected_uid: String,
    conv_pin_recovery_target: Option<String>,
    pin_locked: Arc<AtomicBool>,
    login_mode: LoginClientMode,
}

struct AtomicResetGuard(Arc<AtomicBool>);

impl Drop for AtomicResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

enum WsControlCmd {
    Repull,
    FullResync,
}

async fn run_update_check_task(
    http: reqwest::Client,
    inflight: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    manual: bool,
) {
    let _guard = AtomicResetGuard(inflight);
    match crate::updater::check_latest_release(&http, crate::updater::CURRENT_VERSION).await {
        Ok(crate::updater::UpdateCheckOutcome::Available(rel)) => {
            emit_log(
                &event_tx,
                &repaint,
                format!(
                    "[UPDATE] New version available on GitHub: v{} (current v{})",
                    rel.version,
                    crate::updater::CURRENT_VERSION
                ),
            );
            let _ = event_tx.send(AppEvent::UpdateAvailable {
                release: rel,
                manual,
            });
        }
        Ok(crate::updater::UpdateCheckOutcome::UpToDate {
            current_version,
            latest_tag,
        }) => {
            emit_log(
                &event_tx,
                &repaint,
                format!("[UPDATE] Up to date (current v{current_version}, latest {latest_tag})"),
            );
            let _ = event_tx.send(AppEvent::UpdateUpToDate {
                current_version,
                manual,
            });
        }
        Err(error) => {
            emit_log(
                &event_tx,
                &repaint,
                format!(
                    "[UPDATE] {} failed: {error}",
                    if manual { "Check" } else { "Auto-check" }
                ),
            );
            let _ = event_tx.send(AppEvent::UpdateCheckFailed { error, manual });
        }
    }
    (repaint)();
}

impl WorkerCtx {
    fn current_epoch(&self) -> u64 {
        self.session_epoch.load(Ordering::Acquire)
    }

    fn deps(&self) -> WorkerDeps {
        WorkerDeps {
            http: self.http.clone(),
            safe_public_http: self.safe_public_http.clone(),
            cookie_jar: self.cookie_jar.clone(),
            storage: self.storage.clone(),
            event_tx: self.event_tx.clone(),
            repaint: self.repaint.clone(),
            img_sem: self.img_sem.clone(),
            img_inflight: self.img_inflight.clone(),
            full_img_waiters: self.full_img_waiters.clone(),
            sticker_sem: self.sticker_sem.clone(),
            sticker_cache: self.sticker_cache.clone(),
            resolve_tracker: self.resolve_tracker.clone(),
            async_files: self.async_files.clone(),
            active_conv_id: self.active_conv_id.clone(),
            latest_global_search_req_id: self.latest_global_search_req_id.clone(),
            session_epoch: self.session_epoch.clone(),
            captured_epoch: self.current_epoch(),
            pin_locked: Arc::clone(&self.pin_locked),
        }
    }

    fn is_pin_locked(&self) -> bool {
        self.pin_corrupt_locked
            || self
                .pin_record
                .as_ref()
                .is_some_and(|rec| rec.enabled && rec.locked)
    }

    fn sync_pin_locked_flag(&self) {
        self.pin_locked
            .store(self.is_pin_locked(), Ordering::Release);
    }

    fn resolve_current_or_saved_uid(&self) -> String {
        self.session
            .as_ref()
            .map(|s| canonical_conv_id(&s.uid, false))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.storage
                    .lock()
                    .ok()
                    .and_then(|st| st.get_kv("uid"))
                    .map(|u| canonical_conv_id(&u, false))
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                self.pin_record
                    .as_ref()
                    .map(|r| canonical_conv_id(&r.locked_uid, false))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default()
    }

    fn resolve_recovery_expected_uid(&self) -> String {
        self.pin_record
            .as_ref()
            .map(|r| canonical_conv_id(&r.locked_uid, false))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.session
                    .as_ref()
                    .map(|s| canonical_conv_id(&s.uid, false))
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                self.storage
                    .lock()
                    .ok()
                    .and_then(|st| st.get_kv("uid"))
                    .map(|u| canonical_conv_id(&u, false))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_default()
    }

    fn pin_snapshot(&self, recovery_error: Option<String>) -> PinStatusSnapshot {
        if self.pin_corrupt_locked {
            let locked_uid = if !self.pin_recovery_expected_uid.is_empty() {
                self.pin_recovery_expected_uid.clone()
            } else {
                self.resolve_recovery_expected_uid()
            };
            PinStatusSnapshot {
                has_pin: true,
                enabled: true,
                locked: true,
                auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
                failed_attempts: 0,
                cooldown_remaining_secs: 0,
                recovery_qr_active: self.pin_recovery_qr_pending,
                locked_uid,
                recovery_error,
            }
        } else {
            to_status_snapshot(
                self.pin_record.as_ref(),
                now_ms(),
                self.pin_recovery_qr_pending,
                recovery_error,
            )
        }
    }

    fn persist_pin_record(&self, rec: &PinStoredRecord) -> Result<(), String> {
        let sealed = protect_pin_record_b64(rec)?;
        let st = self
            .storage
            .lock()
            .map_err(|_| "Không thể truy cập cơ sở dữ liệu để lưu PIN.".to_string())?;
        st.set_pin_record_raw(&sealed)
    }

    fn clear_persisted_pin_record(&self) -> Result<(), String> {
        let st = self
            .storage
            .lock()
            .map_err(|_| "Không thể truy cập cơ sở dữ liệu để xóa PIN.".to_string())?;
        st.clear_pin_record()
    }

    fn emit(&self, ev: AppEvent) {
        let ev = redact_event_if_locked(self.is_pin_locked(), ev);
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

    fn rebuild_zalo_http(&mut self) {
        let (http, cookie_jar) = build_zalo_http_client();
        self.http = http;
        self.cookie_jar = cookie_jar;
    }

    fn cancel_active_mobile_sync_flag(&mut self) {
        if let Some(active) = self.mobile_sync.take() {
            active.cancelled.store(true, Ordering::Release);
        }
    }

    fn cancel_update_download(&self) {
        if let Some(flag) = &self.update_download_cancel {
            flag.store(true, Ordering::Release);
        }
    }

    fn cancel_ai_addon_download(&self) {
        if let Some(flag) = &self.ai_addon_dl_cancel {
            flag.store(true, Ordering::Release);
        }
    }

    fn sync_ai_settings_persisted(&self) {
        let _ = save_ai_settings(&self.ai_settings);
        if let Ok(st) = self.storage.lock() {
            let _ = st.set_kv("ai_api_key", &self.ai_settings.api_key);
        }
    }

    fn spawn_ai_addon_check(
        &self,
        internal_tx: &mpsc::UnboundedSender<InternalMsg>,
        manual: bool,
    ) {
        if self
            .ai_addon_check_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.ai_addon_check_inflight);
        let http = self.update_http_api.clone();
        let itx = internal_tx.clone();
        tokio::spawn(async move {
            let _guard = AtomicResetGuard(guard_flag);
            let result = discover_latest_ai_addon(&http).await;
            let _ = itx.send(InternalMsg::AiAddonDiscovered { result, manual });
        });
    }

    fn spawn_ai_addon_download(
        &mut self,
        asset_opt: Option<AiAddonAssetInfo>,
        internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    ) {
        if self
            .ai_addon_dl_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.ai_addon_dl_inflight);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.ai_addon_dl_cancel = Some(Arc::clone(&cancel_flag));
        let http_api = self.update_http_api.clone();
        let http_dl = self.update_http_dl.clone();
        let itx = internal_tx.clone();
        let event_tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        let fallback_asset = self.ai_addon_asset.clone();

        tokio::spawn(async move {
            let _guard = AtomicResetGuard(guard_flag);
            let resolved = match asset_opt.or(fallback_asset) {
                Some(a) => Ok(a),
                None => match discover_latest_ai_addon(&http_api).await {
                    Ok(Some(a)) => Ok(a),
                    Ok(None) => Err(
                        "Bản phát hành GitHub hiện tại chưa đính kèm gói LVZ-AI-*-x64.exe."
                            .to_string(),
                    ),
                    Err(e) => Err(e),
                },
            };
            let asset = match resolved {
                Ok(a) => a,
                Err(error) => {
                    let _ = event_tx.send(AppEvent::AiAddonDownloadFailed { error });
                    (repaint)();
                    return;
                }
            };

            let _ = event_tx.send(AppEvent::AiAddonDownloadProgress {
                downloaded: 0,
                total: asset.asset_size,
            });
            (repaint)();

            let ptx = event_tx.clone();
            let prepaint = Arc::clone(&repaint);
            let res = download_and_install_ai_addon(&http_dl, &asset, &cancel_flag, move |d, t| {
                let _ = ptx.send(AppEvent::AiAddonDownloadProgress {
                    downloaded: d,
                    total: t,
                });
                (prepaint)();
            })
            .await;

            match res {
                Ok((addon_path, sha256_verified)) => {
                    let _ = itx.send(InternalMsg::AiAddonInstalledReady {
                        addon_path,
                        version: asset.version,
                        sha256_verified,
                    });
                }
                Err(error) => {
                    let _ = event_tx.send(AppEvent::AiAddonDownloadFailed { error });
                    (repaint)();
                }
            }
        });
    }

    fn spawn_update_check(&self, manual: bool) {
        if self
            .update_check_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.update_check_inflight);
        let http = self.update_http_api.clone();
        let event_tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        let _ = event_tx.send(AppEvent::UpdateCheckStarted { manual });
        (repaint)();

        tokio::spawn(run_update_check_task(
            http,
            guard_flag,
            event_tx,
            repaint,
            manual,
        ));
    }

    fn spawn_update_download(&mut self, release: crate::updater::UpdateReleaseInfo) {
        if self
            .update_download_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.update_download_inflight);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.update_download_cancel = Some(Arc::clone(&cancel_flag));
        let http = self.update_http_dl.clone();
        let event_tx = self.event_tx.clone();
        let repaint = Arc::clone(&self.repaint);
        let target_version = release.version.clone();

        emit_log(
            &event_tx,
            &repaint,
            format!(
                "[UPDATE] Downloading {} ({})...",
                release.asset_name,
                format_file_size(release.asset_size)
            ),
        );
        let _ = event_tx.send(AppEvent::UpdateDownloadProgress {
            downloaded: 0,
            total: release.asset_size,
        });
        (repaint)();

        tokio::spawn(async move {
            let _guard = AtomicResetGuard(guard_flag);
            let progress_tx = event_tx.clone();
            let progress_repaint = Arc::clone(&repaint);
            let res = crate::updater::download_and_verify_installer(
                &http,
                &release,
                &cancel_flag,
                move |downloaded, total| {
                    let _ = progress_tx.send(AppEvent::UpdateDownloadProgress {
                        downloaded,
                        total,
                    });
                    (progress_repaint)();
                },
            )
            .await;

            match res {
                Ok((installer_path, sha256_verified)) => {
                    emit_log(
                        &event_tx,
                        &repaint,
                        format!(
                            "[UPDATE] Installer ready: {} (sha256_verified={sha256_verified})",
                            installer_path.display()
                        ),
                    );
                    let _ = event_tx.send(AppEvent::UpdateReadyToInstall {
                        installer_path,
                        version: target_version,
                        sha256_verified,
                    });
                }
                Err(error) => {
                    emit_log(
                        &event_tx,
                        &repaint,
                        format!("[UPDATE] Download failed: {error}"),
                    );
                    let _ = event_tx.send(AppEvent::UpdateDownloadFailed { error });
                }
            }
            (repaint)();
        });
    }

    fn update_call_bridge_init(&mut self) {
        if let Some(sess) = &self.session {
            let init_payload = build_init_payload(sess, &Storage::data_dir(), "init");
            self.call_bridge.set_init_payload(init_payload);
            if self.call_bridge.is_running() {
                let upd = build_init_payload(sess, &Storage::data_dir(), "updateLocal");
                let _ = self.call_bridge.send_if_running(upd);
            }
        }
    }

    async fn clear_account_caches_and_media(&mut self, rebuild_http: bool) {
        self.session_epoch.fetch_add(1, Ordering::AcqRel);
        self.latest_global_search_req_id.store(0, Ordering::Release);
        self.cancel_active_mobile_sync_flag();
        self.hist_cooldown.clear();
        self.async_files.clear();
        if let Ok(mut sc) = self.sticker_cache.lock() {
            sc.clear();
        }
        if let Ok(mut rt) = self.resolve_tracker.lock() {
            rt.clear();
        }
        if let Ok(mut inf) = self.img_inflight.lock() {
            inf.clear();
        }
        if let Ok(mut fw) = self.full_img_waiters.lock() {
            for (_, waiters) in fw.drain() {
                for w in waiters {
                    self.emit(AppEvent::FullImageFailed {
                        url: w,
                        error: "Đã đăng xuất phiên làm việc.".to_string(),
                    });
                }
            }
        }
        if rebuild_http {
            self.rebuild_zalo_http();
        }
        let avatars_dir = Storage::data_dir().join("avatars");
        let _ = tokio::task::spawn_blocking(move || {
            if avatars_dir.exists() {
                let _ = std::fs::remove_dir_all(&avatars_dir);
            }
        })
        .await;
    }
}

async fn attempt_saved_session_login(
    ctx: &mut WorkerCtx,
    sek: &str,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    retry_attempt: u32,
) {
    ctx.in_offline_retry = false;
    ctx.log("[AUTH] Found saved zpw_sek session, attempting getLoginInfo...");
    ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Initializing));

    let cached_convs = ctx
        .storage
        .lock()
        .ok()
        .and_then(|st| st.load_conversations().ok())
        .unwrap_or_default();

    match fetch_login_info(&ctx.http, &ctx.imei, sek, ctx.login_mode.api_type()).await {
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
            activate_session(ctx, session, internal_tx).await;
        }
        Err(LoginError::AuthRejected(code, msg)) => {
            let locked_now = ctx.is_pin_locked();
            ctx.log(format!(
                "[AUTH] Saved session rejected (code={code}: {msg}), clearing zpw_sek{}",
                if locked_now {
                    " (holding QR until PIN unlock)"
                } else {
                    " and requesting fresh QR"
                }
            ));
            if let Ok(st) = ctx.storage.lock() {
                let _ = st.remove_kv("zpw_sek");
            }
            ctx.rebuild_zalo_http();
            if !locked_now {
                start_qr_flow(ctx, internal_tx).await;
            }
        }
        Err(LoginError::Transient(msg)) => {
            ctx.in_offline_retry = true;
            ctx.log(format!(
                "[AUTH] Transient login failure ({msg}); keeping zpw_sek for offline retry"
            ));
            if !cached_convs.is_empty() {
                ctx.emit(AppEvent::ConversationsLoaded(cached_convs));
            }
            ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::OfflineRetry(msg)));

            let backoff_secs = match retry_attempt {
                0 => 5,
                1 => 15,
                _ => 30,
            };
            if retry_attempt < 3 {
                let itx = internal_tx.clone();
                let epoch = ctx.current_epoch();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
                    let _ = itx.send(InternalMsg::AutoRetrySessionLogin {
                        attempt: retry_attempt + 1,
                        epoch,
                    });
                });
            }
        }
    }
}

fn format_pin_mismatch_error(rec: &PinStoredRecord, now_wall_ms: i64) -> String {
    let remain = remaining_cooldown_secs(rec, now_wall_ms);
    if remain > 0 {
        format!(
            "Mã PIN không đúng (sai {} lần). Vui lòng thử lại sau {remain} giây.",
            rec.failed_attempts
        )
    } else {
        format!("Mã PIN không đúng (sai {} lần).", rec.failed_attempts)
    }
}

fn init_pin_state_on_boot(
    storage: &Storage,
) -> (Option<PinStoredRecord>, bool, PinStatusSnapshot) {
    let now = now_ms();
    let Some(raw) = storage.get_pin_record_raw() else {
        return (None, false, to_status_snapshot(None, now, false, None));
    };
    match unprotect_pin_record_b64(&raw) {
        Ok(None) => (None, false, to_status_snapshot(None, now, false, None)),
        Ok(Some(mut rec)) => {
            if rec.enabled {
                rec.locked = true;
                if rec.locked_uid.trim().is_empty() {
                    if let Some(uid) = storage
                        .get_kv("uid")
                        .map(|u| canonical_conv_id(&u, false))
                        .filter(|u| !u.is_empty())
                    {
                        rec.locked_uid = uid;
                    }
                }
                match protect_pin_record_b64(&rec) {
                    Ok(sealed) => {
                        if let Err(e) = storage.set_pin_record_raw(&sealed) {
                            let err = format!(
                                "Không thể lưu trạng thái khóa PIN lúc khởi động: {e}"
                            );
                            let snap = to_status_snapshot(Some(&rec), now, false, Some(err));
                            return (Some(rec), false, snap);
                        }
                    }
                    Err(e) => {
                        let uid = storage
                            .get_kv("uid")
                            .map(|u| canonical_conv_id(&u, false))
                            .unwrap_or_default();
                        let snap = PinStatusSnapshot {
                            has_pin: true,
                            enabled: true,
                            locked: true,
                            auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
                            failed_attempts: 0,
                            cooldown_remaining_secs: 0,
                            recovery_qr_active: false,
                            locked_uid: uid,
                            recovery_error: Some(format!(
                                "Không thể mã hóa DPAPI bản ghi PIN lúc khởi động ({e}) — vui lòng dùng Quên mã PIN (QR)."
                            )),
                        };
                        return (None, true, snap);
                    }
                }
            }
            let snap = to_status_snapshot(Some(&rec), now, false, None);
            (Some(rec), false, snap)
        }
        Err(e) => {
            let uid = storage
                .get_kv("uid")
                .map(|u| canonical_conv_id(&u, false))
                .unwrap_or_default();
            let snap = PinStatusSnapshot {
                has_pin: true,
                enabled: true,
                locked: true,
                auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
                failed_attempts: 0,
                cooldown_remaining_secs: 0,
                recovery_qr_active: false,
                locked_uid: uid,
                recovery_error: Some(format!(
                    "Dữ liệu khóa PIN bị hỏng hoặc không giải mã được ({e}) — dùng Quên mã PIN (QR) để khôi phục."
                )),
            };
            (None, true, snap)
        }
    }
}

fn handle_setup_pin(
    ctx: &mut WorkerCtx,
    current_pin: Option<String>,
    new_pin: String,
    auto_lock_secs: u32,
) {
    if ctx.pin_corrupt_locked {
        let err = "Dữ liệu PIN hiện tại bị hỏng — vui lòng dùng Quên mã PIN (QR) để khôi phục.".to_string();
        let snap = ctx.pin_snapshot(Some(err.clone()));
        ctx.emit(AppEvent::PinVerifyFailed {
            error: err.clone(),
            state: snap,
        });
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }
    if ctx.is_pin_locked() {
        let err = "Không thể thiết lập hoặc đổi mã PIN khi ứng dụng đang khóa.".to_string();
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }

    let is_change = ctx.pin_record.is_some();
    if let Some(mut existing) = ctx.pin_record.take() {
        let Some(cur) = current_pin.as_deref().filter(|s| !s.is_empty()) else {
            ctx.pin_record = Some(existing);
            let err = "Vui lòng nhập mã PIN hiện tại để đổi mã PIN mới.".to_string();
            ctx.emit(AppEvent::PinVerifyFailed {
                error: err.clone(),
                state: ctx.pin_snapshot(None),
            });
            ctx.emit(AppEvent::ToastNotice {
                message: err,
                is_error: true,
            });
            return;
        };
        let now = now_ms();
        let verify_res = verify_pin_attempt(&mut existing, cur, now);
        if let Err(e) = ctx.persist_pin_record(&existing) {
            ctx.log(format!("[PIN] Failed to persist PIN verification attempt: {e}"));
        }
        ctx.pin_record = Some(existing.clone());
        ctx.sync_pin_locked_flag();
        match verify_res {
            Ok(true) => {}
            Ok(false) => {
                let err = format_pin_mismatch_error(&existing, now);
                ctx.emit(AppEvent::PinVerifyFailed {
                    error: err.clone(),
                    state: ctx.pin_snapshot(None),
                });
                ctx.emit(AppEvent::ToastNotice {
                    message: err,
                    is_error: true,
                });
                return;
            }
            Err(err) => {
                ctx.emit(AppEvent::PinVerifyFailed {
                    error: err.clone(),
                    state: ctx.pin_snapshot(None),
                });
                ctx.emit(AppEvent::ToastNotice {
                    message: err,
                    is_error: true,
                });
                return;
            }
        }
    }

    let snapped_secs = AUTO_LOCK_PRESET_SECS[preset_index_for_secs(auto_lock_secs)];
    let uid = ctx.resolve_current_or_saved_uid();
    let new_rec = match setup_or_change_pin(&new_pin, snapped_secs, uid) {
        Ok(r) => r,
        Err(err) => {
            ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
            ctx.emit(AppEvent::ToastNotice {
                message: err,
                is_error: true,
            });
            return;
        }
    };
    if let Err(err) = ctx.persist_pin_record(&new_rec) {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }
    ctx.pin_record = Some(new_rec);
    ctx.pin_corrupt_locked = false;
    ctx.sync_pin_locked_flag();
    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
    ctx.emit(AppEvent::ToastNotice {
        message: if is_change {
            "Đã đổi mã PIN thành công.".to_string()
        } else {
            "Đã bật khóa mã PIN 5 chữ số.".to_string()
        },
        is_error: false,
    });
}

fn handle_update_pin_auto_lock(ctx: &mut WorkerCtx, auto_lock_secs: u32) {
    if ctx.is_pin_locked() {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: "Không thể đổi thời gian tự khóa khi ứng dụng đang khóa.".to_string(),
            is_error: true,
        });
        return;
    }
    let Some(mut rec) = ctx.pin_record.clone().filter(|r| r.enabled) else {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: "Chưa có mã PIN đang bật để cập nhật tự khóa.".to_string(),
            is_error: true,
        });
        return;
    };
    let snapped = AUTO_LOCK_PRESET_SECS[preset_index_for_secs(auto_lock_secs)];
    rec.auto_lock_secs = snapped;
    if let Err(err) = ctx.persist_pin_record(&rec) {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }
    ctx.pin_record = Some(rec);
    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
    ctx.emit(AppEvent::ToastNotice {
        message: format!(
            "Đã cập nhật tự khóa PIN: {}.",
            format_timeout_label(snapped)
        ),
        is_error: false,
    });
}

fn handle_set_pin_enabled(ctx: &mut WorkerCtx, current_pin: String, enabled: bool) {
    if ctx.pin_corrupt_locked {
        let err = "Dữ liệu PIN bị hỏng — dùng Quên mã PIN (QR) để khôi phục.".to_string();
        let snap = ctx.pin_snapshot(Some(err.clone()));
        ctx.emit(AppEvent::PinVerifyFailed {
            error: err.clone(),
            state: snap,
        });
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }
    if ctx.is_pin_locked() {
        let err = "Không thể thay đổi trạng thái PIN khi ứng dụng đang khóa — hãy mở khóa bằng PIN trước.".to_string();
        ctx.emit(AppEvent::PinVerifyFailed {
            error: err.clone(),
            state: ctx.pin_snapshot(None),
        });
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
        return;
    }
    let Some(mut rec) = ctx.pin_record.clone() else {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: "Chưa thiết lập mã PIN.".to_string(),
            is_error: true,
        });
        return;
    };

    let now = now_ms();
    let verify_res = verify_pin_attempt(&mut rec, &current_pin, now);
    if let Err(e) = ctx.persist_pin_record(&rec) {
        ctx.log(format!("[PIN] Failed to persist SetPinEnabled attempt: {e}"));
    }
    ctx.pin_record = Some(rec.clone());
    ctx.sync_pin_locked_flag();

    match verify_res {
        Ok(true) => {
            if !enabled {
                if let Err(err) = ctx.clear_persisted_pin_record() {
                    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
                    ctx.emit(AppEvent::ToastNotice {
                        message: err,
                        is_error: true,
                    });
                    return;
                }
                ctx.pin_record = None;
                ctx.sync_pin_locked_flag();
                ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
                ctx.emit(AppEvent::ToastNotice {
                    message: "Đã tắt và gỡ khóa mã PIN.".to_string(),
                    is_error: false,
                });
            } else {
                rec.enabled = true;
                if let Err(err) = ctx.persist_pin_record(&rec) {
                    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
                    ctx.emit(AppEvent::ToastNotice {
                        message: err,
                        is_error: true,
                    });
                    return;
                }
                ctx.pin_record = Some(rec);
                ctx.sync_pin_locked_flag();
                ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
                ctx.emit(AppEvent::ToastNotice {
                    message: "Khóa mã PIN đang được bật.".to_string(),
                    is_error: false,
                });
            }
        }
        Ok(false) => {
            let err = format_pin_mismatch_error(&rec, now);
            ctx.emit(AppEvent::PinVerifyFailed {
                error: err.clone(),
                state: ctx.pin_snapshot(None),
            });
            ctx.emit(AppEvent::ToastNotice {
                message: err,
                is_error: true,
            });
        }
        Err(err) => {
            ctx.emit(AppEvent::PinVerifyFailed {
                error: err.clone(),
                state: ctx.pin_snapshot(None),
            });
            ctx.emit(AppEvent::ToastNotice {
                message: err,
                is_error: true,
            });
        }
    }
}

fn handle_lock_now(ctx: &mut WorkerCtx) {
    if ctx.pin_corrupt_locked {
        ctx.sync_pin_locked_flag();
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        return;
    }
    if let Some(mut rec) = ctx.pin_record.clone().filter(|r| r.enabled) {
        rec.locked = true;
        if rec.locked_uid.trim().is_empty() {
            let uid = ctx.resolve_current_or_saved_uid();
            if !uid.is_empty() {
                rec.locked_uid = uid;
            }
        }
        if let Err(e) = ctx.persist_pin_record(&rec) {
            ctx.log(format!("[PIN] LockNow persist failed: {e}"));
        }
        ctx.pin_record = Some(rec);
        ctx.sync_pin_locked_flag();
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
    }
}

fn handle_unlock_with_pin(ctx: &mut WorkerCtx, pin: String) -> bool {
    if ctx.pin_corrupt_locked {
        let err = "Dữ liệu PIN bị hỏng — dùng Quên mã PIN (QR) để khôi phục.".to_string();
        let snap = ctx.pin_snapshot(Some(err.clone()));
        ctx.emit(AppEvent::PinVerifyFailed {
            error: err,
            state: snap,
        });
        return false;
    }
    let Some(mut rec) = ctx.pin_record.clone() else {
        ctx.sync_pin_locked_flag();
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        return false;
    };
    let now = now_ms();
    let verify_res = verify_pin_attempt(&mut rec, &pin, now);
    if let Err(e) = ctx.persist_pin_record(&rec) {
        ctx.log(format!("[PIN] Unlock persist failed: {e}"));
    }
    ctx.pin_record = Some(rec.clone());
    ctx.sync_pin_locked_flag();

    match verify_res {
        Ok(true) => {
            ctx.pin_recovery_qr_pending = false;
            ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
            true
        }
        Ok(false) => {
            let err = format_pin_mismatch_error(&rec, now);
            ctx.emit(AppEvent::PinVerifyFailed {
                error: err,
                state: ctx.pin_snapshot(None),
            });
            false
        }
        Err(err) => {
            ctx.emit(AppEvent::PinVerifyFailed {
                error: err,
                state: ctx.pin_snapshot(None),
            });
            false
        }
    }
}

async fn handle_start_forgot_pin_qr_recovery(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    if ctx.pin_record.is_none() && !ctx.pin_corrupt_locked {
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        return;
    }
    ctx.conv_pin_recovery_target = None;
    handle_end_call(ctx, internal_tx, true).await;
    ctx.active_call.clear();
    ctx.in_offline_retry = false;
    ctx.cancel_qr();
    ctx.cancel_ws();
    ctx.call_bridge.shutdown_async().await;
    prepare_forgot_pin_qr_recovery_state(ctx);
    start_qr_flow(ctx, internal_tx).await;
}

async fn handle_start_conv_pin_qr_recovery(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    conv_id: String,
) {
    let cid = conv_id.trim().to_string();
    if cid.is_empty() {
        return;
    }
    ctx.conv_pin_recovery_target = Some(cid);
    handle_end_call(ctx, internal_tx, true).await;
    ctx.active_call.clear();
    ctx.in_offline_retry = false;
    ctx.cancel_qr();
    ctx.cancel_ws();
    ctx.call_bridge.shutdown_async().await;
    prepare_forgot_pin_qr_recovery_state(ctx);
    start_qr_flow(ctx, internal_tx).await;
}

fn prepare_forgot_pin_qr_recovery_state(ctx: &mut WorkerCtx) {
    let expected_uid = ctx.resolve_recovery_expected_uid();
    ctx.session_epoch.fetch_add(1, Ordering::AcqRel);
    ctx.session = None;
    if let Ok(mut active) = ctx.active_conv_id.lock() {
        *active = None;
    }
    if let Ok(st) = ctx.storage.lock() {
        let _ = st.set_kv("zpw_sek", "");
    }
    ctx.emit(AppEvent::CallStatusChanged {
        available: ctx.call_bridge.is_available(),
        in_call: false,
        summary: String::new(),
    });
    ctx.emit(AppEvent::WsStatusChanged(WsStatus::Disconnected));

    ctx.pin_recovery_qr_pending = true;
    ctx.pin_recovery_expected_uid = expected_uid;
    ctx.sync_pin_locked_flag();
    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
}

fn handle_cancel_forgot_pin_qr_recovery(ctx: &mut WorkerCtx) {
    ctx.pin_recovery_qr_pending = false;
    ctx.conv_pin_recovery_target = None;
    ctx.cancel_qr();
    ctx.sync_pin_locked_flag();
    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
}

fn verify_and_apply_qr_recovery_session(ctx: &mut WorkerCtx, session: &SessionInfo) -> bool {
    let expected = canonical_conv_id(&ctx.pin_recovery_expected_uid, false);
    let next_uid = canonical_conv_id(&session.uid, false);
    if !expected.is_empty() && next_uid != expected {
        ctx.pin_recovery_qr_pending = false;
        ctx.conv_pin_recovery_target = None;
        ctx.cancel_qr();
        let msg = "Tài khoản Zalo vừa quét QR không khớp với tài khoản đã khóa trước đó. Để bảo vệ toàn bộ lịch sử tin nhắn cục bộ, LVZ từ chối mở khóa. Hãy quét đúng QR của tài khoản cũ hoặc bấm Đăng xuất hẳn để đổi tài khoản mới.".to_string();
        ctx.log(format!(
            "[PIN] QR recovery rejected: uid mismatch (expected={expected}, got={next_uid})"
        ));
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(Some(msg.clone()))));
        ctx.emit(AppEvent::ToastNotice {
            message: msg,
            is_error: true,
        });
        false
    } else if let Some(conv_id) = ctx.conv_pin_recovery_target.take() {
        ctx.pin_recovery_qr_pending = false;
        ctx.pin_recovery_expected_uid.clear();
        ctx.sync_pin_locked_flag();
        ctx.emit(AppEvent::ConvPinQrRecovered { conv_id });
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: "Đã xác minh QR đúng tài khoản và gỡ khóa PIN cuộc trò chuyện — 100% tin nhắn được giữ nguyên!".to_string(),
            is_error: false,
        });
        true
    } else {
        if let Err(e) = ctx.clear_persisted_pin_record() {
            ctx.log(format!("[PIN] clear_pin_record during QR recovery failed: {e}"));
        }
        ctx.pin_record = None;
        ctx.pin_corrupt_locked = false;
        ctx.pin_recovery_qr_pending = false;
        ctx.pin_recovery_expected_uid.clear();
        ctx.sync_pin_locked_flag();
        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
        ctx.emit(AppEvent::ToastNotice {
            message: "Đã xác minh QR đúng tài khoản và gỡ khóa PIN — 100% dữ liệu & tin nhắn được giữ nguyên!".to_string(),
            is_error: false,
        });
        true
    }
}

fn prepare_login_mode_relogin_state(ctx: &mut WorkerCtx, mode: LoginClientMode) {
    ctx.login_mode = mode;
    ctx.session_epoch.fetch_add(1, Ordering::AcqRel);
    ctx.session = None;
    ctx.in_offline_retry = false;
    if let Ok(mut active) = ctx.active_conv_id.lock() {
        *active = None;
    }
    if let Ok(st) = ctx.storage.lock() {
        let _ = st.set_kv("zpw_sek", "");
    }
    ctx.emit(AppEvent::CallStatusChanged {
        available: ctx.call_bridge.is_available(),
        in_call: false,
        summary: String::new(),
    });
    ctx.emit(AppEvent::WsStatusChanged(WsStatus::Disconnected));
    ctx.emit(AppEvent::MobileSyncProgress {
        active: false,
        message: String::new(),
    });
    ctx.emit(AppEvent::LoginClientModeChanged(mode));
    ctx.emit(AppEvent::ToastNotice {
        message: format!(
            "Đã chuyển sang chế độ {} — vui lòng quét lại mã QR (100% tin nhắn & dữ liệu được giữ nguyên).",
            mode.label()
        ),
        is_error: false,
    });
}

async fn handle_set_login_client_mode(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    mode: LoginClientMode,
    relogin: bool,
) {
    mode.save();
    let changed = ctx.login_mode != mode;
    ctx.login_mode = mode;
    ctx.log(format!(
        "[AUTH] Login mode set to {} (zpw_type={})",
        mode.label(),
        mode.api_type()
    ));

    if ctx.is_pin_locked() || ctx.pin_recovery_qr_pending {
        ctx.emit(AppEvent::LoginClientModeChanged(mode));
        return;
    }

    if ctx.session.is_some() {
        if relogin && changed {
            handle_end_call(ctx, internal_tx, true).await;
            ctx.active_call.clear();
            ctx.cancel_qr();
            ctx.cancel_ws();
            ctx.cancel_active_mobile_sync_flag();
            ctx.call_bridge.shutdown_async().await;
            prepare_login_mode_relogin_state(ctx, mode);
            start_qr_flow(ctx, internal_tx).await;
        } else {
            ctx.emit(AppEvent::LoginClientModeChanged(mode));
        }
    } else {
        ctx.emit(AppEvent::LoginClientModeChanged(mode));
        if changed || ctx.qr_cancel.is_some() {
            ctx.in_offline_retry = false;
            ctx.cancel_qr();
            start_qr_flow(ctx, internal_tx).await;
        }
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

    let (pin_record, pin_corrupt_locked, boot_pin_snapshot) = init_pin_state_on_boot(&storage);
    let pin_locked_now = pin_corrupt_locked
        || pin_record
            .as_ref()
            .is_some_and(|rec| rec.enabled && rec.locked);
    let pin_locked = Arc::new(AtomicBool::new(pin_locked_now));

    let imei = if let Some(existing) = storage.get_kv("imei") {
        existing
    } else {
        let fresh = uuid::Uuid::new_v4().to_string();
        let _ = storage.set_kv("imei", &fresh);
        fresh
    };

    let saved_sek = storage.get_kv("zpw_sek").filter(|s| !s.is_empty());

    let (http, cookie_jar) = build_zalo_http_client();
    let safe_public_http = build_safe_public_http_client();

    let _ = std::fs::write(log_file_path(), "");

    let (call_ev_tx, mut call_ev_rx) = mpsc::unbounded_channel::<CallBridgeEvent>();
    let call_bridge = CallBridge::new(call_ev_tx);
    let (ai_ev_tx, mut ai_ev_rx) = mpsc::unbounded_channel::<AiBridgeEvent>();
    let ai_bridge = AiBridge::new(ai_ev_tx);
    let mut ai_settings = load_ai_settings();
    if ai_settings.api_key.trim().is_empty() {
        if let Some(saved_ai_key) = storage.get_kv("ai_api_key") {
            if !saved_ai_key.trim().is_empty() {
                ai_settings.api_key = saved_ai_key;
            }
        }
    }
    let ai_addon_exe = locate_ai_addon_exe(&ai_settings);
    let ai_adjacent_path = find_adjacent_ai_addon_exe();
    let ai_boot_history = storage.load_ai_messages(100).unwrap_or_default();
    let (call_signal_tx, mut call_signal_rx) = mpsc::unbounded_channel::<VoiceCallSignalJob>();
    tokio::spawn(async move {
        while let Some(job) = call_signal_rx.recv().await {
            execute_voicecall_signal(
                job.deps,
                job.session,
                job.internal_tx,
                job.command,
                job.data,
                job.forward_recv_signal,
                job.exempt_session_abort,
                job.retry_transient,
            )
            .await;
            if let Some(tx) = job.done_tx {
                let _ = tx.send(());
            }
        }
    });

    let mut ctx = WorkerCtx {
        http,
        safe_public_http,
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
        full_img_waiters: Arc::new(Mutex::new(HashMap::new())),
        sticker_sem: Arc::new(Semaphore::new(4)),
        sticker_cache: Arc::new(Mutex::new(StickerCacheState::default())),
        resolve_tracker: Arc::new(Mutex::new(ResolveTracker::default())),
        mobile_sync: None,
        last_auto_transfer_ts: 0,
        hist_cooldown: HashMap::new(),
        async_files: Arc::new(AsyncFileWaiterHub::default()),
        active_conv_id: Arc::new(Mutex::new(None)),
        latest_global_search_req_id: Arc::new(AtomicU64::new(0)),
        session_epoch: Arc::new(AtomicU64::new(1)),
        sync_in_flight: Arc::new(AtomicBool::new(false)),
        in_offline_retry: false,
        call_bridge,
        active_call: ActiveCallTracker::default(),
        call_signal_tx,
        update_http_api: crate::updater::build_update_http_client(Duration::from_secs(15)),
        update_http_dl: crate::updater::build_update_http_client(Duration::from_secs(300)),
        update_check_inflight: Arc::new(AtomicBool::new(false)),
        update_download_inflight: Arc::new(AtomicBool::new(false)),
        update_download_cancel: None,
        ai_bridge,
        ai_settings: ai_settings.clone(),
        ai_addon_exe: ai_addon_exe.clone(),
        ai_addon_asset: None,
        ai_addon_check_inflight: Arc::new(AtomicBool::new(false)),
        ai_addon_dl_inflight: Arc::new(AtomicBool::new(false)),
        ai_addon_dl_cancel: None,
        ai_active_streaming: HashMap::new(),
        ai_model_req_id: 0,
        pin_record,
        pin_corrupt_locked,
        pin_recovery_qr_pending: false,
        pin_recovery_expected_uid: String::new(),
        conv_pin_recovery_target: None,
        pin_locked,
        login_mode: LoginClientMode::load_saved(),
    };

    ctx.emit(AppEvent::LoginClientModeChanged(ctx.login_mode));
    ctx.emit(AppEvent::PinStateChanged(boot_pin_snapshot));
    if ctx.pin_corrupt_locked {
        ctx.log("[PIN] Fail-closed: corrupt/tampered DPAPI PIN record detected on boot");
    } else if ctx.is_pin_locked() {
        ctx.log("[PIN] Cold-boot lock active");
    }

    ctx.emit(AppEvent::AiRuntimeBooted {
        addon_installed: ai_addon_exe.is_some(),
        addon_path: ai_addon_exe,
        adjacent_path: ai_adjacent_path,
        settings: Box::new(ai_settings),
        history: ai_boot_history,
    });

    ctx.log(format!(
        "[BOOT] LVZ initialized (imei={}, login_mode={} type={}, call_available={})",
        ctx.imei,
        ctx.login_mode.id(),
        ctx.login_mode.api_type(),
        ctx.call_bridge.is_available()
    ));
    ctx.emit(AppEvent::CallStatusChanged {
        available: ctx.call_bridge.is_available(),
        in_call: false,
        summary: String::new(),
    });

    // Startup LRU pruning of avatars disk cache (keeps cache <= 120 MB).
    {
        let prune_etx = ctx.event_tx.clone();
        let prune_repaint = ctx.repaint.clone();
        let avatars_dir = Storage::data_dir().join("avatars");
        tokio::spawn(async move {
            if let Ok((removed, remaining)) = tokio::task::spawn_blocking(move || {
                prune_disk_cache_dir(&avatars_dir, MAX_AVATAR_DISK_CACHE_BYTES)
            })
            .await
            {
                if removed > 0 {
                    emit_log(
                        &prune_etx,
                        &prune_repaint,
                        format!(
                            "[CACHE] Pruned {removed} old avatar/media cache files (remaining {})",
                            format_file_size(remaining)
                        ),
                    );
                }
            }
        });
    }

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalMsg>();
    ctx.spawn_ai_addon_check(&internal_tx, false);

    if let Some(sek) = saved_sek {
        attempt_saved_session_login(&mut ctx, &sek, &internal_tx, 0).await;
    } else if !ctx.is_pin_locked() {
        start_qr_flow(&mut ctx, &internal_tx).await;
    }

    // Automatic GitHub Release update check (~2s after startup, then every 6 hours).
    {
        let boot_http = ctx.update_http_api.clone();
        let boot_inflight = Arc::clone(&ctx.update_check_inflight);
        let boot_etx = ctx.event_tx.clone();
        let boot_repaint = Arc::clone(&ctx.repaint);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if boot_inflight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return;
            }
            run_update_check_task(boot_http, boot_inflight, boot_etx, boot_repaint, false).await;
        });
    }
    let mut update_poll_interval = tokio::time::interval(Duration::from_secs(6 * 3600));
    update_poll_interval.tick().await;

    loop {
        tokio::select! {
            _ = update_poll_interval.tick() => {
                ctx.spawn_update_check(false);
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    UiCommand::RefreshQr => {
                        if !ctx.is_pin_locked() || ctx.pin_recovery_qr_pending {
                            ctx.in_offline_retry = false;
                            start_qr_flow(&mut ctx, &internal_tx).await;
                        }
                    }
                    UiCommand::RetrySessionLogin => {
                        if ctx.session.is_none() && !ctx.pin_recovery_qr_pending {
                            let sek_opt = ctx
                                .storage
                                .lock()
                                .ok()
                                .and_then(|st| st.get_kv("zpw_sek"))
                                .filter(|s| !s.is_empty());
                            if let Some(sek) = sek_opt {
                                attempt_saved_session_login(&mut ctx, &sek, &internal_tx, 0).await;
                            } else if !ctx.is_pin_locked() {
                                start_qr_flow(&mut ctx, &internal_tx).await;
                            }
                        }
                    }
                    UiCommand::RefreshConversations => {
                        if let Some(sess) = ctx.session.clone() {
                            if ctx
                                .sync_in_flight
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                            {
                                let deps = ctx.deps();
                                let itx = internal_tx.clone();
                                let ws_tx = ctx.ws_repull_tx.clone();
                                let guard_flag = ctx.sync_in_flight.clone();
                                tokio::spawn(async move {
                                    let _guard = AtomicFlagGuard(guard_flag);
                                    sync_all_data(&deps, &sess, &itx, false).await;
                                    if deps.is_current_session() {
                                        if let Some(tx) = ws_tx {
                                            let _ = tx.send(WsControlCmd::Repull);
                                        }
                                    }
                                });
                            } else {
                                ctx.log("[SYNC] Refresh skipped: sync already in flight");
                                if let Some(tx) = &ctx.ws_repull_tx {
                                    let _ = tx.send(WsControlCmd::Repull);
                                }
                            }
                        }
                    }
                    UiCommand::FullResync => {
                        if let Some(sess) = ctx.session.clone() {
                            if ctx
                                .sync_in_flight
                                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                                .is_ok()
                            {
                                if let Ok(st) = ctx.storage.lock() {
                                    let _ = st.reset_all_queue_cursors();
                                }
                                ctx.log("[SYNC] Starting full deep sync (cursors reset, all queues + mediastore + read states)...");
                                let deps = ctx.deps();
                                let itx = internal_tx.clone();
                                let ws_tx = ctx.ws_repull_tx.clone();
                                let guard_flag = ctx.sync_in_flight.clone();
                                tokio::spawn(async move {
                                    let _guard = AtomicFlagGuard(guard_flag);
                                    sync_all_data(&deps, &sess, &itx, true).await;
                                    if deps.is_current_session() {
                                        if let Some(tx) = ws_tx {
                                            let _ = tx.send(WsControlCmd::FullResync);
                                        }
                                    }
                                });
                            } else {
                                ctx.log("[SYNC] FullResync skipped: sync already in flight");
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
                            let deps = ctx.deps();
                            let ws_repull = ctx.ws_repull_tx.clone();
                            let is_send2me = !sess.send2me_id.is_empty() && peer_id == sess.send2me_id;
                            tokio::spawn(async move {
                                handle_load_older_history(
                                    deps,
                                    sess,
                                    ws_repull,
                                    conv_id,
                                    peer_id,
                                    is_group,
                                    is_send2me,
                                    oldest_msg_id,
                                )
                                .await;
                            });
                        } else {
                            ctx.emit(AppEvent::HistoryLoadDone {
                                conv_id,
                                added: 0,
                                note: "Chưa đăng nhập — không thể tải thêm lịch sử từ máy chủ.".to_string(),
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
                                let deps = ctx.deps();
                                tokio::spawn(async move {
                                    let mut fetched = Vec::new();
                                    if let Ok(cloud) = fetch_cloud_history(&deps.http, &sess, &conv_id, &peer_id, is_group, is_oa, None).await {
                                        fetched.extend(cloud);
                                    }
                                    if is_group {
                                        if let Ok(ms) = fetch_group_mediastore_preview(&deps.http, &sess, &conv_id, &peer_id).await {
                                            fetched.extend(ms);
                                        }
                                    }
                                    if !fetched.is_empty() && deps.is_current_session() {
                                        if let Ok(mut st) = deps.storage.lock() {
                                            if !deps.is_current_session() {
                                                return;
                                            }
                                            let _ = st.insert_messages_batch(&fetched);
                                            st.backfill_missing_sender_names();
                                            st.reconcile_conversation_by_id(&conv_id);
                                            st.reconcile_unread_counts();
                                            let is_active = deps
                                                .active_conv_id
                                                .lock()
                                                .ok()
                                                .and_then(|g| g.clone())
                                                .as_deref()
                                                == Some(conv_id.as_str());
                                            if is_active {
                                                if let Ok(merged) = st.load_messages(&conv_id, 500) {
                                                    deps.emit_if_current(AppEvent::MessagesLoaded {
                                                        conv_id: conv_id.clone(),
                                                        messages: merged,
                                                    });
                                                }
                                            }
                                            if let Ok(convs) = st.load_conversations() {
                                                deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
                                            }
                                        }
                                        deps.log(format!("[SYNC] History loaded {} items for {}", fetched.len(), conv_id));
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
                                let _ = handle_send_message(deps, sess, conv_id, peer_id, is_group, text).await;
                            });
                        }
                    }
                    UiCommand::SendPhotoBytes { conv_id, peer_id, is_group, filename, bytes, width, height, caption } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                let _ = handle_send_photo(deps, sess, conv_id, peer_id, is_group, filename, bytes, width, height, caption).await;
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
                    UiCommand::DownloadAttachedFile {
                        req_id,
                        url,
                        suggested_name,
                        dest_path,
                    } => {
                        handle_download_attached_file(
                            &ctx,
                            req_id,
                            url,
                            suggested_name,
                            dest_path,
                        );
                    }
                    UiCommand::FinalizeStagedDownload {
                        req_id,
                        staged_path,
                        dest_path,
                    } => {
                        handle_finalize_staged_download(&ctx, req_id, staged_path, dest_path);
                    }
                    UiCommand::LoadStickerPack { cate_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_load_sticker_pack(deps, sess, cate_id).await;
                            });
                        } else {
                            ctx.emit(AppEvent::StickerPackFailed {
                                cate_id,
                                error: "Chưa đăng nhập — không thể tải bộ sticker.".to_string(),
                            });
                        }
                    }
                    UiCommand::SendSticker { conv_id, peer_id, is_group, sticker_id, cate_id, stype, preview_url } => {
                        if let Some(sess) = ctx.session.clone() {
                            let thumb_override = ctx
                                .sticker_cache
                                .lock()
                                .ok()
                                .and_then(|sc| sc.get(sticker_id))
                                .map(|item| sticker_display_url(&item));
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
                        let deps = ctx.deps();
                        tokio::task::spawn_blocking(move || {
                            if !deps.is_current_session() {
                                return;
                            }
                            let hits = with_read_only_storage(&deps.storage, |st| {
                                st.search_messages_in_conv(&conv_id, &query, media_filter, 200)
                                    .unwrap_or_default()
                            })
                            .unwrap_or_default();
                            deps.emit_if_current(AppEvent::InChatSearchResults {
                                req_id,
                                conv_id,
                                query,
                                hits,
                            });
                        });
                    }
                    UiCommand::SearchGlobal {
                        req_id,
                        query,
                        scope,
                    } => {
                        ctx.latest_global_search_req_id
                            .store(req_id, Ordering::Release);
                        let deps = ctx.deps();
                        tokio::task::spawn_blocking(move || {
                            if !deps.is_current_session()
                                || deps.latest_global_search_req_id.load(Ordering::Acquire)
                                    != req_id
                            {
                                return;
                            }
                            let (convs, hits) = with_read_only_storage(&deps.storage, |st| {
                                st.search_global(&query, scope, 120).unwrap_or_default()
                            })
                            .unwrap_or_default();
                            if deps.latest_global_search_req_id.load(Ordering::Acquire) != req_id {
                                return;
                            }
                            deps.emit_if_current(AppEvent::GlobalSearchResults {
                                req_id,
                                query,
                                convs,
                                hits,
                            });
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
                        let deps = ctx.deps();
                        let itx = internal_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            if !deps.is_current_session() {
                                return;
                            }
                            enum AroundLookup {
                                Found(String, Vec<ChatMessage>),
                                MissingLocalHistory,
                            }
                            let loaded = with_read_only_storage(&deps.storage, |st| {
                                let found = st.find_message_by_id_or_cli(
                                    &conv_id,
                                    &target_msg_id,
                                    &target_msg_id,
                                );
                                if found.is_none() && target_ts <= 0 {
                                    return Ok::<AroundLookup, String>(
                                        AroundLookup::MissingLocalHistory,
                                    );
                                }
                                let resolved_id = found
                                    .map(|m| m.msg_id)
                                    .unwrap_or_else(|| target_msg_id.clone());
                                let msgs = st.load_messages_around(
                                    &conv_id,
                                    &resolved_id,
                                    target_ts,
                                    150,
                                )?;
                                Ok::<AroundLookup, String>(AroundLookup::Found(resolved_id, msgs))
                            });
                            match loaded {
                                Some(Ok(AroundLookup::MissingLocalHistory)) => {
                                    deps.emit_if_current(AppEvent::MessagesLoadedAround {
                                        req_id,
                                        conv_id,
                                        messages: Vec::new(),
                                        target_msg_id: String::new(),
                                    });
                                    deps.emit_if_current(AppEvent::ToastNotice {
                                        message: "Tin nhắn đã ghim này chưa có trong lịch sử cục bộ — hãy bấm Đồng bộ sâu hoặc Đồng bộ ĐT để tải thêm.".to_string(),
                                        is_error: false,
                                    });
                                }
                                Some(Ok(AroundLookup::Found(resolved_id, msgs))) => {
                                    if !deps.is_current_session() {
                                        return;
                                    }
                                    let mut to_resolve = Vec::new();
                                    for m in &msgs {
                                        if m.msg_type == "chat.sticker"
                                            && !m.thumb_url.contains("#frames=")
                                        {
                                            if let Some(sid) =
                                                extract_sticker_id_from_url(&m.thumb_url)
                                            {
                                                to_resolve.push((
                                                    m.conv_id.clone(),
                                                    m.msg_id.clone(),
                                                    sid,
                                                ));
                                            }
                                        }
                                    }
                                    if !to_resolve.is_empty() {
                                        let _ =
                                            itx.send(InternalMsg::StickersDiscovered(to_resolve));
                                    }
                                    deps.emit_if_current(AppEvent::MessagesLoadedAround {
                                        req_id,
                                        conv_id,
                                        messages: msgs,
                                        target_msg_id: resolved_id,
                                    });
                                }
                                _ => {}
                            }
                        });
                    }
                    UiCommand::LoadLatestMessages { conv_id } => {
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = Some(conv_id.clone());
                        }
                        let deps = ctx.deps();
                        let itx = internal_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            if !deps.is_current_session() {
                                return;
                            }
                            let loaded = with_read_only_storage(&deps.storage, |st| {
                                st.load_messages(&conv_id, 500)
                            });
                            if let Some(Ok(msgs)) = loaded {
                                if !deps.is_current_session() {
                                    return;
                                }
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
                                deps.emit_if_current(AppEvent::MessagesLoaded {
                                    conv_id,
                                    messages: msgs,
                                });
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
                        } else {
                            ctx.emit(AppEvent::GroupMembersFailed {
                                conv_id,
                                error: "Chưa đăng nhập — không thể tải danh sách thành viên.".to_string(),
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
                    UiCommand::LoadPinnedMessages { conv_id, peer_id, is_group, force_remote } => {
                        let deps = ctx.deps();
                        let sess = ctx.session.clone();
                        tokio::spawn(async move {
                            handle_load_pinned_messages(deps, sess, conv_id, peer_id, is_group, force_remote).await;
                        });
                    }
                    UiCommand::PinMessage { conv_id, peer_id, is_group, msg } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_pin_message(deps, sess, conv_id, peer_id, is_group, *msg).await;
                            });
                        } else {
                            ctx.emit(AppEvent::ToastNotice {
                                message: "Cần đăng nhập trước khi ghim tin nhắn.".to_string(),
                                is_error: true,
                            });
                        }
                    }
                    UiCommand::UnpinMessage { conv_id, peer_id, is_group, topic_id, topic_type } => {
                        if let Some(sess) = ctx.session.clone() {
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                handle_unpin_message(deps, sess, conv_id, peer_id, is_group, topic_id, topic_type).await;
                            });
                        } else {
                            ctx.emit(AppEvent::ToastNotice {
                                message: "Cần đăng nhập trước khi bỏ ghim tin nhắn.".to_string(),
                                is_error: true,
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
                                let _ = handle_send_location(deps, sess, conv_id, peer_id, is_group, lat, lon, label).await;
                            });
                        }
                    }
                    UiCommand::StartCall { conv_id, peer_id, is_video } => {
                        handle_start_call(&mut ctx, &conv_id, &peer_id, is_video);
                    }
                    UiCommand::StartGroupCall { conv_id, peer_id, is_video, callee_ids } => {
                        handle_start_group_call(&mut ctx, &conv_id, &peer_id, is_video, &callee_ids);
                    }
                    UiCommand::EndCall => {
                        handle_end_call(&mut ctx, &internal_tx, false).await;
                    }
                    UiCommand::CheckForUpdates { manual } => {
                        ctx.spawn_update_check(manual);
                    }
                    UiCommand::DownloadUpdate { release } => {
                        ctx.spawn_update_download(*release);
                    }
                    UiCommand::CancelUpdateDownload => {
                        ctx.cancel_update_download();
                    }
                    UiCommand::CheckAiAddonRelease { manual } => {
                        ctx.spawn_ai_addon_check(&internal_tx, manual);
                    }
                    UiCommand::InstallAiAddonFromGitHub { asset } => {
                        ctx.spawn_ai_addon_download(asset.map(|b| *b), &internal_tx);
                    }
                    UiCommand::CancelAiAddonDownload => {
                        ctx.cancel_ai_addon_download();
                    }
                    UiCommand::UseLocalAiAddonPath { path } => {
                        handle_use_local_ai_addon(&mut ctx, path);
                    }
                    UiCommand::DismissAiOptionalPrompt => {
                        ctx.ai_settings.prompt_dismissed = true;
                        ctx.sync_ai_settings_persisted();
                    }
                    UiCommand::SetAiAddonEnabled { enabled } => {
                        ctx.ai_settings.enabled = enabled;
                        ctx.sync_ai_settings_persisted();
                        if !enabled {
                            ctx.ai_bridge.shutdown_async().await;
                        } else if let Some(exe) = ctx.ai_addon_exe.clone() {
                            if !ctx.ai_settings.api_key.trim().is_empty() {
                                let _ = ctx.ai_bridge.ensure_started(&exe, &ctx.ai_settings);
                            }
                        }
                    }
                    UiCommand::SaveAiSettings { settings } => {
                        handle_save_ai_settings(&mut ctx, *settings).await;
                    }
                    UiCommand::FetchAiModels => {
                        handle_fetch_ai_models(&mut ctx);
                    }
                    UiCommand::SendAiTask {
                        req_id,
                        mode,
                        prompt,
                        attachment_path,
                        attachment_name,
                        target_lang,
                        export_format,
                        export_filename,
                        zalo_conv_id,
                        zalo_conv_title,
                    } => {
                        handle_send_ai_task(
                            &mut ctx,
                            AiTaskLaunch {
                                req_id,
                                mode,
                                prompt,
                                attachment_path,
                                attachment_name,
                                target_lang,
                                export_format,
                                export_filename,
                                zalo_conv_id,
                                zalo_conv_title,
                            },
                        );
                    }
                    UiCommand::AiAnalyzeRemoteZaloFile {
                        req_id,
                        url,
                        filename,
                        action,
                        target_lang,
                    } => {
                        handle_ai_remote_zalo_file(
                            &mut ctx,
                            &internal_tx,
                            req_id,
                            url,
                            filename,
                            action,
                            target_lang,
                        );
                    }
                    UiCommand::CancelAiTask { req_id } => {
                        let _ = ctx.ai_bridge.send_rpc(&json!({
                            "cmd": "cancel_task",
                            "req_id": req_id,
                        }));
                        if ctx.ai_active_streaming.remove(&req_id).is_some() {
                            ctx.emit(AppEvent::AiTaskFailed {
                                req_id,
                                error: "Đã dừng tác vụ AI theo yêu cầu.".to_string(),
                            });
                        }
                    }
                    UiCommand::ClearAiHistory => {
                        ctx.ai_active_streaming.clear();
                        if let Ok(st) = ctx.storage.lock() {
                            let _ = st.clear_ai_messages();
                        }
                        ctx.emit(AppEvent::AiHistoryCleared);
                    }
                    UiCommand::SetupPin {
                        current_pin,
                        new_pin,
                        auto_lock_secs,
                    } => {
                        handle_setup_pin(&mut ctx, current_pin, new_pin, auto_lock_secs);
                    }
                    UiCommand::UpdatePinAutoLock { auto_lock_secs } => {
                        handle_update_pin_auto_lock(&mut ctx, auto_lock_secs);
                    }
                    UiCommand::SetPinEnabled {
                        current_pin,
                        enabled,
                    } => {
                        handle_set_pin_enabled(&mut ctx, current_pin, enabled);
                    }
                    UiCommand::LockNow => {
                        handle_lock_now(&mut ctx);
                    }
                    UiCommand::UnlockWithPin { pin } => {
                        if handle_unlock_with_pin(&mut ctx, pin)
                            && ctx.session.is_none()
                            && ctx.qr_cancel.is_none()
                            && !ctx.in_offline_retry
                        {
                            let sek_opt = ctx
                                .storage
                                .lock()
                                .ok()
                                .and_then(|st| st.get_kv("zpw_sek"))
                                .filter(|s| !s.is_empty());
                            if let Some(sek) = sek_opt {
                                attempt_saved_session_login(&mut ctx, &sek, &internal_tx, 0).await;
                            } else {
                                start_qr_flow(&mut ctx, &internal_tx).await;
                            }
                        }
                    }
                    UiCommand::StartForgotPinQrRecovery => {
                        handle_start_forgot_pin_qr_recovery(&mut ctx, &internal_tx).await;
                    }
                    UiCommand::StartConvPinQrRecovery { conv_id } => {
                        handle_start_conv_pin_qr_recovery(&mut ctx, &internal_tx, conv_id).await;
                    }
                    UiCommand::CancelForgotPinQrRecovery => {
                        handle_cancel_forgot_pin_qr_recovery(&mut ctx);
                    }
                    UiCommand::SetLoginClientMode { mode, relogin } => {
                        handle_set_login_client_mode(&mut ctx, &internal_tx, mode, relogin).await;
                    }
                    UiCommand::Shutdown => {
                        handle_end_call(&mut ctx, &internal_tx, true).await;
                        ctx.active_call.clear();
                        ctx.in_offline_retry = false;
                        ctx.cancel_qr();
                        ctx.cancel_ws();
                        ctx.cancel_active_mobile_sync_flag();
                        ctx.cancel_update_download();
                        ctx.cancel_ai_addon_download();
                        ctx.ai_bridge.shutdown_async().await;
                        ctx.call_bridge.shutdown_async().await;
                        break;
                    }
                    UiCommand::Logout => {
                        handle_end_call(&mut ctx, &internal_tx, true).await;
                        ctx.active_call.clear();
                        ctx.in_offline_retry = false;
                        ctx.cancel_qr();
                        ctx.cancel_ws();
                        ctx.call_bridge.shutdown_async().await;
                        ctx.session = None;
                        if let Ok(mut active) = ctx.active_conv_id.lock() {
                            *active = None;
                        }
                        ctx.clear_account_caches_and_media(true).await;
                        if let Ok(mut st) = ctx.storage.lock() {
                            let _ = st.clear_account_data();
                        }
                        ctx.pin_record = None;
                        ctx.pin_corrupt_locked = false;
                        ctx.pin_recovery_qr_pending = false;
                        ctx.pin_recovery_expected_uid.clear();
                        ctx.conv_pin_recovery_target = None;
                        ctx.sync_pin_locked_flag();
                        ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(None)));
                        ctx.emit(AppEvent::CallStatusChanged {
                            available: ctx.call_bridge.is_available(),
                            in_call: false,
                            summary: String::new(),
                        });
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
            Some(call_ev) = call_ev_rx.recv() => {
                handle_call_bridge_event(&mut ctx, &internal_tx, call_ev);
            }
            Some(ai_ev) = ai_ev_rx.recv() => {
                handle_ai_bridge_event(&mut ctx, ai_ev);
            }
            Some(imsg) = internal_rx.recv() => {
                match imsg {
                    InternalMsg::SelfProfileSynced {
                        display_name,
                        avatar_url,
                        epoch,
                    } => {
                        if ctx.current_epoch() == epoch {
                            if let Some(s) = ctx.session.as_mut() {
                                if !display_name.is_empty() {
                                    s.display_name = display_name;
                                }
                                if !avatar_url.is_empty() {
                                    s.self_avatar_url = avatar_url;
                                }
                            }
                            ctx.update_call_bridge_init();
                        }
                    }
                    InternalMsg::AutoRetrySessionLogin { attempt, epoch } => {
                        if ctx.in_offline_retry
                            && ctx.session.is_none()
                            && ctx.qr_cancel.is_none()
                            && !ctx.pin_recovery_qr_pending
                            && ctx.current_epoch() == epoch
                        {
                            let sek_opt = ctx
                                .storage
                                .lock()
                                .ok()
                                .and_then(|st| st.get_kv("zpw_sek"))
                                .filter(|s| !s.is_empty());
                            if let Some(sek) = sek_opt {
                                attempt_saved_session_login(&mut ctx, &sek, &internal_tx, attempt).await;
                            }
                        }
                    }
                    InternalMsg::QrConfirmed { zpw_sek, .. } => {
                        ctx.in_offline_retry = false;
                        ctx.log("[QR] Confirmed on mobile, calling getLoginInfo...");
                        match fetch_login_info(&ctx.http, &ctx.imei, &zpw_sek, ctx.login_mode.api_type()).await {
                            Ok(session) => {
                                if ctx.pin_recovery_qr_pending {
                                    if verify_and_apply_qr_recovery_session(&mut ctx, &session) {
                                        activate_session(&mut ctx, session, &internal_tx).await;
                                    }
                                } else if ctx.is_pin_locked() {
                                    ctx.cancel_qr();
                                    let msg = "Ứng dụng đang khóa PIN — vui lòng mở khóa PIN hoặc dùng Quên mã PIN (QR).".to_string();
                                    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(Some(msg))));
                                } else {
                                    activate_session(&mut ctx, session, &internal_tx).await;
                                }
                            }
                            Err(e) => {
                                let err_str = e.to_string();
                                ctx.log(format!("[AUTH] getLoginInfo failed: {err_str}"));
                                if ctx.pin_recovery_qr_pending {
                                    ctx.pin_recovery_qr_pending = false;
                                    ctx.conv_pin_recovery_target = None;
                                    let err_msg = format!("Xác minh QR thất bại: {err_str}");
                                    ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(Some(err_msg.clone()))));
                                    ctx.emit(AppEvent::ToastNotice {
                                        message: err_msg,
                                        is_error: true,
                                    });
                                } else {
                                    ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Error(err_str)));
                                }
                            }
                        }
                    }
                    InternalMsg::QrFailed(reason) => {
                        ctx.log(format!("[QR] Flow stopped: {reason}"));
                        if ctx.pin_recovery_qr_pending {
                            ctx.pin_recovery_qr_pending = false;
                            ctx.conv_pin_recovery_target = None;
                            let err_msg = format!("Mã QR khôi phục đã dừng hoặc hết hạn: {reason}");
                            ctx.emit(AppEvent::PinStateChanged(ctx.pin_snapshot(Some(err_msg))));
                        } else {
                            ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::Expired(reason)));
                        }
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
                            let deps = ctx.deps();
                            tokio::spawn(async move {
                                resolve_stickers_detail(deps, sess, stickers).await;
                            });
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
                    InternalMsg::RefreshPinnedMessages { conv_id, peer_id, is_group } => {
                        let deps = ctx.deps();
                        let sess = ctx.session.clone();
                        tokio::spawn(async move {
                            handle_load_pinned_messages(deps, sess, conv_id, peer_id, is_group, true).await;
                        });
                    }
                    InternalMsg::RefreshActivePinnedMessages => {
                        let active_cid = ctx
                            .active_conv_id
                            .lock()
                            .ok()
                            .and_then(|g| g.clone());
                        if let Some(cid) = active_cid {
                            let conv_opt = ctx
                                .storage
                                .lock()
                                .ok()
                                .and_then(|st| st.get_conversation(&cid));
                            if let Some(conv) = conv_opt {
                                let deps = ctx.deps();
                                let sess = ctx.session.clone();
                                tokio::spawn(async move {
                                    handle_load_pinned_messages(
                                        deps,
                                        sess,
                                        conv.id,
                                        conv.peer_id,
                                        conv.is_group,
                                        true,
                                    )
                                    .await;
                                });
                            }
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
                                    ctx.cancel_active_mobile_sync_flag();
                                    ctx.emit(AppEvent::MobileSyncProgress {
                                        active: false,
                                        message: "Bạn đã từ chối yêu cầu đồng bộ trên điện thoại.".to_string(),
                                    });
                                }
                                2 => {
                                    ctx.log("[MOBILE-SYNC] Phone busy restoring");
                                    ctx.cancel_active_mobile_sync_flag();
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
                                ctx.cancel_active_mobile_sync_flag();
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
                            handle_mobile_sync_backup_ready(&mut ctx, &sess, &internal_tx, info);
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
                    InternalMsg::VoipControlReceived { ctrl, epoch } => {
                        if ctx.current_epoch() == epoch && ctx.session.is_some() {
                            handle_incoming_voip_control(&mut ctx, &ctrl);
                        }
                    }
                    InternalMsg::CallRecvSignal { command, data, epoch } => {
                        if ctx.current_epoch() == epoch {
                            ctx.active_call.on_recv_signal(command, &data);
                            let _ = ctx.call_bridge.send_if_running(json!({
                                "type": "recvSignal",
                                "command": command,
                                "data": data,
                            }));
                        }
                    }
                    InternalMsg::CallStartFailed {
                        command,
                        call_id,
                        epoch,
                    } => {
                        if ctx.current_epoch() == epoch {
                            ctx.active_call
                                .clear_if_matching(command, call_id.as_ref());
                        }
                    }
                    InternalMsg::AiAddonDiscovered { result, manual } => {
                        match result {
                            Ok(asset) => {
                                ctx.ai_addon_asset = asset.clone();
                                ctx.emit(AppEvent::AiAddonAssetDiscovered {
                                    asset: asset.map(Box::new),
                                    manual,
                                });
                            }
                            Err(err) => {
                                if manual {
                                    ctx.emit(AppEvent::ToastNotice {
                                        message: format!("Không kiểm tra được gói LVZ-AI trên GitHub: {err}"),
                                        is_error: true,
                                    });
                                }
                            }
                        }
                    }
                    InternalMsg::AiAddonInstalledReady {
                        addon_path,
                        version,
                        sha256_verified,
                    } => {
                        ctx.ai_settings.enabled = true;
                        ctx.ai_settings.installed_version = version.clone();
                        ctx.sync_ai_settings_persisted();
                        ctx.ai_addon_exe = Some(addon_path.clone());
                        ctx.emit(AppEvent::AiAddonInstalled {
                            addon_path,
                            version,
                            sha256_verified,
                        });
                    }
                    InternalMsg::AiRemoteFileReady {
                        req_id,
                        path,
                        filename,
                        action,
                        target_lang,
                    } => {
                        let (mode, default_prompt) = match action {
                            AiFileAction::Summarize => (
                                AiChatMode::ReadFile,
                                format!("Đọc và tóm tắt nội dung chính của tệp \"{filename}\" bằng Tiếng Việt."),
                            ),
                            AiFileAction::Translate => (
                                AiChatMode::TranslateFile,
                                format!("Dịch chi tiết tệp \"{filename}\" sang {target_lang}, giữ nguyên bố cục."),
                            ),
                        };
                        handle_send_ai_task(
                            &mut ctx,
                            AiTaskLaunch {
                                req_id,
                                mode,
                                prompt: default_prompt,
                                attachment_path: Some(path),
                                attachment_name: filename,
                                target_lang,
                                export_format: None,
                                export_filename: None,
                                zalo_conv_id: None,
                                zalo_conv_title: String::new(),
                            },
                        );
                    }
                }
            }
            else => break,
        }
    }
    ctx.active_call.clear();
    ctx.ai_bridge.shutdown_async().await;
    ctx.call_bridge.shutdown_async().await;
}

struct AiTaskLaunch {
    req_id: u64,
    mode: AiChatMode,
    prompt: String,
    attachment_path: Option<PathBuf>,
    attachment_name: String,
    target_lang: String,
    export_format: Option<String>,
    export_filename: Option<String>,
    zalo_conv_id: Option<String>,
    zalo_conv_title: String,
}

fn ensure_ai_ready_for_request(ctx: &mut WorkerCtx) -> Result<(), String> {
    if !ctx.ai_settings.enabled {
        return Err("Trợ lý AI đang tắt. Hãy bật lại trong Cài đặt AI để sử dụng.".to_string());
    }
    let Some(addon_exe) = ctx.ai_addon_exe.clone() else {
        return Err(
            "Gói mở rộng LVZ-AI.exe chưa được cài đặt. Bấm 'Cài gói AI' để tải thêm từ GitHub Releases."
                .to_string(),
        );
    };
    if ctx.ai_settings.api_key.trim().is_empty() {
        return Err(
            "Chưa nhập OpenAI API key. Hãy mở Cài đặt AI để cấu hình trước khi dùng.".to_string(),
        );
    }
    ctx.ai_bridge.ensure_started(&addon_exe, &ctx.ai_settings)
}

fn handle_use_local_ai_addon(ctx: &mut WorkerCtx, path: PathBuf) {
    if !path.is_file() || !crate::updater::has_pe_mz_header(&path) {
        ctx.emit(AppEvent::AiAddonDownloadFailed {
            error: format!("Tệp không phải LVZ-AI.exe hợp lệ: {}", path.display()),
        });
        return;
    }
    ctx.ai_settings.custom_addon_path = path.to_string_lossy().to_string();
    ctx.ai_settings.enabled = true;
    ctx.sync_ai_settings_persisted();
    ctx.ai_addon_exe = locate_ai_addon_exe(&ctx.ai_settings);
    let version = if ctx.ai_settings.installed_version.trim().is_empty() {
        "local".to_string()
    } else {
        ctx.ai_settings.installed_version.clone()
    };
    ctx.emit(AppEvent::AiAddonInstalled {
        addon_path: path,
        version,
        sha256_verified: false,
    });
    ctx.emit(AppEvent::ToastNotice {
        message: "Đã gắn gói mở rộng LVZ-AI cục bộ thành công.".to_string(),
        is_error: false,
    });
}

async fn handle_save_ai_settings(ctx: &mut WorkerCtx, mut new_settings: AiAddonSettings) {
    if new_settings.base_url.trim().is_empty() {
        new_settings.base_url = "https://api.openai.com/v1".to_string();
    }
    if new_settings.wire_api.trim().is_empty() {
        new_settings.wire_api = "responses".to_string();
    }
    if new_settings.installed_version.is_empty() {
        new_settings.installed_version = ctx.ai_settings.installed_version.clone();
    }
    ctx.ai_settings = new_settings;
    ctx.sync_ai_settings_persisted();
    ctx.ai_addon_exe = locate_ai_addon_exe(&ctx.ai_settings);

    if !ctx.ai_settings.enabled {
        ctx.ai_bridge.shutdown_async().await;
    } else if ctx.ai_bridge.is_running() {
        let _ = ctx
            .ai_bridge
            .send_rpc(&build_configure_rpc(&ctx.ai_settings));
    }

    ctx.emit(AppEvent::ToastNotice {
        message: "Đã lưu cấu hình OpenAI AI (API key được mã hóa DPAPI trên máy).".to_string(),
        is_error: false,
    });
}

fn handle_fetch_ai_models(ctx: &mut WorkerCtx) {
    if let Err(error) = ensure_ai_ready_for_request(ctx) {
        ctx.emit(AppEvent::AiModelsFailed { error });
        return;
    }
    ctx.ai_model_req_id = ctx.ai_model_req_id.wrapping_add(1).max(1);
    let req_id = ctx.ai_model_req_id;
    if let Err(error) = ctx.ai_bridge.send_rpc(&json!({
        "cmd": "list_models",
        "req_id": req_id,
    })) {
        ctx.emit(AppEvent::AiModelsFailed { error });
    }
}

const MAX_ATTACHED_FILE_BYTES: u64 = 1024 * 1024 * 1024;
const ATTACHED_DL_PROGRESS_BYTES: u64 = 256 * 1024;
const ATTACHED_DL_PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

pub fn sanitize_attachment_filename(raw: &str) -> String {
    crate::win_native::sanitize_windows_filename(raw)
}

fn has_filename_extension(name: &str) -> bool {
    let Some(dot_idx) = name.rfind('.') else {
        return false;
    };
    if dot_idx == 0 {
        return false;
    }
    let ext = name[dot_idx + 1..].trim();
    !ext.is_empty() && ext.chars().count() <= 20 && !ext.chars().any(char::is_whitespace)
}

fn filename_ext_lower(name: &str) -> Option<String> {
    if !has_filename_extension(name) {
        return None;
    }
    let dot_idx = name.rfind('.')?;
    Some(name[dot_idx + 1..].trim().to_ascii_lowercase())
}

fn split_cd_parameters(header_val: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in header_val.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if in_quotes && ch == '\\' {
            cur.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            cur.push(ch);
            continue;
        }
        if ch == ';' && !in_quotes {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
            cur.clear();
            continue;
        }
        cur.push(ch);
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

fn unquote_cd_value(raw: &str) -> String {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        t.to_string()
    }
}

pub fn parse_content_disposition_filename(header_val: &str) -> Option<String> {
    let mut ext_candidate: Option<String> = None;
    let mut plain_candidate: Option<String> = None;

    for part in split_cd_parameters(header_val) {
        let Some((raw_key, raw_val)) = part.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if key == "filename*" {
            let unquoted = unquote_cd_value(val);
            let decoded = if let Some((charset, rest)) = unquoted.split_once('\'') {
                let encoded = rest
                    .split_once('\'')
                    .map(|(_, v)| v)
                    .unwrap_or(rest);
                if charset.trim().eq_ignore_ascii_case("iso-8859-1") {
                    let bytes = percent_decode_str(encoded).collect::<Vec<u8>>();
                    bytes.into_iter().map(char::from).collect::<String>()
                } else {
                    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
                }
            } else {
                percent_decode_str(&unquoted).decode_utf8_lossy().into_owned()
            };
            let clean = sanitize_attachment_filename(&decoded);
            if !clean.is_empty() {
                ext_candidate = Some(clean);
            }
        } else if key == "filename" {
            let unquoted = unquote_cd_value(val);
            let clean = sanitize_attachment_filename(&unquoted);
            if !clean.is_empty() {
                plain_candidate = Some(clean);
            }
        }
    }

    ext_candidate.or(plain_candidate)
}

fn mime_extension_from_content_type(ct_opt: Option<&str>) -> Option<&'static str> {
    let raw = ct_opt?.split(';').next()?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "application/pdf" => Some("pdf"),
        "application/zip" | "application/x-zip-compressed" => Some("zip"),
        "application/x-rar-compressed" | "application/vnd.rar" => Some("rar"),
        "application/x-7z-compressed" => Some("7z"),
        "application/gzip" | "application/x-gzip" => Some("gz"),
        "application/x-tar" => Some("tar"),
        "application/msword" => Some("doc"),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => Some("docx"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.ms-powerpoint" => Some("ppt"),
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => Some("pptx"),
        "text/csv" => Some("csv"),
        "application/json" | "text/json" => Some("json"),
        "application/xml" | "text/xml" => Some("xml"),
        "text/markdown" => Some("md"),
        "text/html" | "application/xhtml+xml" => Some("html"),
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/svg+xml" => Some("svg"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "audio/mpeg" => Some("mp3"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/ogg" => Some("ogg"),
        "audio/wav" | "audio/x-wav" => Some("wav"),
        // Intentionally never map `text/plain` or `application/octet-stream` to `.txt`/`.bin`.
        _ => None,
    }
}

fn is_generic_file_placeholder(name: &str) -> bool {
    let t = name.trim();
    t.is_empty()
        || t.eq_ignore_ascii_case("tệp đính kèm")
        || t.eq_ignore_ascii_case("file đính kèm")
        || t.eq_ignore_ascii_case("[file đính kèm]")
}

pub fn resolve_attachment_filename(
    suggested_name: &str,
    content_disposition: Option<&str>,
    final_url: &str,
    content_type: Option<&str>,
) -> String {
    let msg_name = if is_generic_file_placeholder(suggested_name) {
        String::new()
    } else {
        sanitize_attachment_filename(suggested_name)
    };
    let cd_name = content_disposition
        .and_then(parse_content_disposition_filename)
        .filter(|s| !is_generic_file_placeholder(s));
    let url_name = url::Url::parse(final_url.trim())
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
                .map(|seg| percent_decode_str(seg).decode_utf8_lossy().into_owned())
        })
        .map(|s| sanitize_attachment_filename(&s))
        .filter(|s| !is_generic_file_placeholder(s))
        .unwrap_or_default();

    let mut chosen = match cd_name {
        Some(cd) => {
            if has_filename_extension(&cd) || msg_name.is_empty() || !has_filename_extension(&msg_name)
            {
                cd
            } else {
                msg_name
            }
        }
        None if !msg_name.is_empty() => msg_name,
        None if !url_name.is_empty() => url_name,
        None => "zalo_attachment".to_string(),
    };

    if !has_filename_extension(&chosen) {
        if let Some(ext) = mime_extension_from_content_type(content_type) {
            let with_ext = sanitize_attachment_filename(&format!("{chosen}.{ext}"));
            if !with_ext.is_empty() {
                chosen = with_ext;
            }
        }
    }
    chosen
}

fn is_html_content_type(ct_opt: Option<&str>) -> bool {
    let Some(raw) = ct_opt.and_then(|s| s.split(';').next()).map(str::trim) else {
        return false;
    };
    raw.eq_ignore_ascii_case("text/html") || raw.eq_ignore_ascii_case("application/xhtml+xml")
}

fn is_json_content_type(ct_opt: Option<&str>) -> bool {
    let Some(raw) = ct_opt.and_then(|s| s.split(';').next()).map(str::trim) else {
        return false;
    };
    raw.eq_ignore_ascii_case("application/json")
        || raw.eq_ignore_ascii_case("text/json")
        || raw.eq_ignore_ascii_case("application/problem+json")
}

fn is_html_ext(ext: Option<&str>) -> bool {
    matches!(ext, Some("html" | "htm" | "xhtml"))
}

fn is_json_ext(ext: Option<&str>) -> bool {
    matches!(ext, Some("json" | "geojson"))
}

fn looks_like_html_error(head: &[u8]) -> bool {
    let without_bom = head.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(head);
    let trimmed_start = without_bom
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &without_bom[idx..]);
    let prefix: Vec<u8> = trimmed_start
        .iter()
        .take(24)
        .map(|b| b.to_ascii_lowercase())
        .collect();
    prefix.starts_with(b"<!doctype html")
        || prefix.starts_with(b"<html")
        || prefix.starts_with(b"<head")
}

fn looks_like_zalo_json_error(buf: &[u8]) -> bool {
    let without_bom = buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(buf);
    let s = String::from_utf8_lossy(without_bom);
    let trimmed = s.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return false;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    if let Some(ec) = map.get("error_code") {
        let nonzero = val_to_i64(ec).is_some_and(|v| v != 0)
            || ec.as_str().is_some_and(|st| !st.trim().is_empty() && st.trim() != "0");
        if nonzero || map.contains_key("error_message") {
            return true;
        }
    }
    if let Some(err_v) = map.get("error") {
        let nonzero = val_to_i64(err_v).is_some_and(|v| v != 0)
            || err_v.as_bool() == Some(true)
            || err_v.as_str().is_some_and(|st| !st.trim().is_empty() && st.trim() != "0");
        if nonzero
            && (map.contains_key("error_message")
                || map.contains_key("message")
                || map.contains_key("msg"))
        {
            return true;
        }
    }
    false
}

fn build_attached_zalo_dl_client() -> reqwest::Client {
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
    apply_env_root_cert(
        reqwest::Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .pool_idle_timeout(Duration::from_secs(20))
            .tcp_keepalive(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600)),
    )
    .build()
    .expect("attached zalo download client build")
}

fn build_attached_public_dl_client(
    pin_domain: Option<(&str, &[SocketAddr])>,
    validate_ssrf: bool,
) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(LVZ_PUBLIC_USER_AGENT),
    );
    let mut builder = reqwest::Client::builder()
        .default_headers(headers)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .pool_idle_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600));
    if validate_ssrf {
        builder = builder.dns_resolver(Arc::new(SsrfSafeDnsResolver));
        if let Some((domain, addrs)) = pin_domain {
            if !addrs.is_empty() {
                builder = builder.resolve_to_addrs(domain, addrs);
            }
        }
    }
    apply_env_root_cert(builder)
        .build()
        .expect("attached public download client build")
}

#[allow(clippy::too_many_arguments)]
async fn download_attached_file_core(
    req_id: u64,
    url: String,
    suggested_name: String,
    dest_path: Option<PathBuf>,
    cookie_jar: Arc<reqwest::cookie::Jar>,
    zpw_sek: String,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    validate_ssrf: bool,
) {
    let emit = |ev: AppEvent| {
        let _ = event_tx.send(ev);
        (repaint)();
    };

    let res = download_attached_file_inner(
        req_id,
        &url,
        &suggested_name,
        dest_path,
        &cookie_jar,
        &zpw_sek,
        &event_tx,
        &repaint,
        validate_ssrf,
    )
    .await;

    match res {
        Ok(ev) => emit(ev),
        Err(error) => emit(AppEvent::FileDownloadFailed { req_id, error }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_attached_file_inner(
    req_id: u64,
    raw_url: &str,
    suggested_name: &str,
    dest_path: Option<PathBuf>,
    cookie_jar: &Arc<reqwest::cookie::Jar>,
    zpw_sek: &str,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
    validate_ssrf: bool,
) -> Result<AppEvent, String> {
    let trimmed = raw_url.trim();
    if !is_safe_http_url(trimmed) {
        return Err("Liên kết tệp đính kèm không hợp lệ hoặc không an toàn.".to_string());
    }
    let mut current_url =
        url::Url::parse(trimmed).map_err(|e| format!("URL tệp đính kèm không hợp lệ: {e}"))?;

    let zalo_client = build_attached_zalo_dl_client();
    let chat_cookie_url = url::Url::parse("https://chat.zalo.me/").ok();
    let wpa_cookie_url = url::Url::parse("https://wpa.chat.zalo.me/").ok();

    const MAX_HOPS: usize = 6;
    let mut resp = None;
    for hop in 0..=MAX_HOPS {
        let attach_cookie = is_allowed_zalo_cookie_url(current_url.as_str());
        let mut req = if attach_cookie {
            let mut r = zalo_client.get(current_url.clone());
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
            let (cookie_hdr, _) =
                build_backup_cookie_header(&[jar_chat, jar_wpa, jar_target], zpw_sek);
            if !cookie_hdr.is_empty() {
                r = r.header(reqwest::header::COOKIE, cookie_hdr);
            }
            r
        } else {
            let pin_addrs = if validate_ssrf {
                validate_public_url_dns(&current_url)
                    .await
                    .map_err(|e| format!("Từ chối địa chỉ tải tệp không an toàn: {}", e.into_string()))?
            } else {
                Vec::new()
            };
            let pin_domain = match current_url.host() {
                Some(url::Host::Domain(domain)) if validate_ssrf && !pin_addrs.is_empty() => {
                    Some((domain, pin_addrs.as_slice()))
                }
                _ => None,
            };
            build_attached_public_dl_client(pin_domain, validate_ssrf).get(current_url.clone())
        };

        // Disable transparent decompression so raw attachment bytes are never altered.
        req = req.header(reqwest::header::ACCEPT_ENCODING, "identity");

        let r = req
            .send()
            .await
            .map_err(|e| format!("Không thể kết nối tải tệp: {e}"))?;

        if attach_cookie {
            let mut set_cookies = r.headers().get_all(reqwest::header::SET_COOKIE).iter();
            cookie_jar.set_cookies(&mut set_cookies, &current_url);
        }

        let status = r.status();
        if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_HOPS {
                return Err("Quá nhiều chuyển hướng HTTP khi tải tệp.".to_string());
            }
            let loc = r
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Phản hồi chuyển hướng thiếu Location header.".to_string())?;
            let next_url = current_url
                .join(loc)
                .map_err(|e| format!("URL chuyển hướng không hợp lệ: {e}"))?;
            if !is_safe_http_url(next_url.as_str()) {
                return Err("Từ chối chuyển hướng tới URL không an toàn.".to_string());
            }
            if current_url.scheme() == "https" && next_url.scheme() != "https" {
                return Err("Từ chối hạ cấp kết nối từ HTTPS xuống HTTP.".to_string());
            }
            current_url = next_url;
            continue;
        }

        if !status.is_success() {
            return Err(format!("Tải tệp thất bại (HTTP {status})."));
        }
        resp = Some(r);
        break;
    }

    let mut resp = resp.ok_or_else(|| "Quá nhiều chuyển hướng HTTP khi tải tệp.".to_string())?;
    let cd_hdr = resp
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ct_hdr = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let resolved_name = resolve_attachment_filename(
        suggested_name,
        cd_hdr.as_deref(),
        current_url.as_str(),
        ct_hdr.as_deref(),
    );
    let resolved_ext = filename_ext_lower(&resolved_name);

    if is_html_content_type(ct_hdr.as_deref()) && !is_html_ext(resolved_ext.as_deref()) {
        return Err(
            "Máy chủ trả về trang HTML thay vì tệp đính kèm (liên kết có thể đã hết hạn)."
                .to_string(),
        );
    }
    if is_json_content_type(ct_hdr.as_deref()) && !is_json_ext(resolved_ext.as_deref()) {
        return Err("Máy chủ trả về phản hồi JSON lỗi thay vì tệp đính kèm.".to_string());
    }

    let total_opt = resp.content_length();
    if total_opt.is_some_and(|len| len > MAX_ATTACHED_FILE_BYTES) {
        return Err("Kích thước tệp vượt giới hạn tối đa 1 GB.".to_string());
    }

    let (final_path, part_path, display_name, stage_dir_opt) = match dest_path {
        Some(dest) => {
            if let Some(parent) = dest.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("Không tạo được thư mục lưu tệp: {e}"))?;
                }
            }
            let mut part_os = dest.as_os_str().to_os_string();
            part_os.push(".part");
            let dname = dest
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| resolved_name.clone());
            (dest, PathBuf::from(part_os), dname, None)
        }
        None => {
            let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let stage_dir = std::env::temp_dir()
                .join("LVZ-Downloads")
                .join(format!("r{req_id}_{seq}"));
            std::fs::create_dir_all(&stage_dir)
                .map_err(|e| format!("Không tạo được thư mục tạm tải tệp: {e}"))?;
            let final_staged = stage_dir.join(&resolved_name);
            let part = stage_dir.join(format!("{resolved_name}.part"));
            (final_staged, part, resolved_name.clone(), Some(stage_dir))
        }
    };

    let _ = event_tx.send(AppEvent::FileDownloadProgress {
        req_id,
        filename: display_name.clone(),
        downloaded: 0,
        total: total_opt,
    });
    (repaint)();

    struct PartCleanupGuard {
        part_path: PathBuf,
        stage_dir: Option<PathBuf>,
        armed: bool,
    }
    impl Drop for PartCleanupGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = std::fs::remove_file(&self.part_path);
                if let Some(ref dir) = self.stage_dir {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
    }
    let mut cleanup = PartCleanupGuard {
        part_path: part_path.clone(),
        stage_dir: stage_dir_opt.clone(),
        armed: true,
    };

    let mut writer: Option<BufWriter<std::fs::File>> = None;
    let mut downloaded: u64 = 0;
    let mut head_sniff: Vec<u8> = Vec::new();
    let mut head_checked = false;
    let mut last_emit_at = Instant::now();
    let mut last_emit_bytes: u64 = 0;

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối tải tệp bị gián đoạn: {e}"))?
    {
        if chunk.is_empty() {
            continue;
        }
        let next_total = downloaded.saturating_add(chunk.len() as u64);
        if next_total > MAX_ATTACHED_FILE_BYTES {
            drop(writer);
            return Err("Kích thước tệp tải về vượt giới hạn tối đa 1 GB.".to_string());
        }
        if head_sniff.len() < 4096 {
            let need = 4096 - head_sniff.len();
            head_sniff.extend_from_slice(&chunk[..chunk.len().min(need)]);
        }
        if !head_checked && !head_sniff.is_empty() {
            head_checked = true;
            if !is_html_ext(resolved_ext.as_deref()) && looks_like_html_error(&head_sniff) {
                drop(writer);
                return Err(
                    "Máy chủ trả về nội dung HTML lỗi thay vì tệp đính kèm.".to_string(),
                );
            }
        }

        if writer.is_none() {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_path)
                .map_err(|e| format!("Không tạo được tệp tạm để tải: {e}"))?;
            writer = Some(BufWriter::new(f));
        }
        if let Some(ref mut w) = writer {
            w.write_all(&chunk)
                .map_err(|e| format!("Lỗi ghi dữ liệu tệp xuống đĩa: {e}"))?;
        }
        downloaded = next_total;

        if downloaded.saturating_sub(last_emit_bytes) >= ATTACHED_DL_PROGRESS_BYTES
            || last_emit_at.elapsed() >= ATTACHED_DL_PROGRESS_INTERVAL
        {
            let _ = event_tx.send(AppEvent::FileDownloadProgress {
                req_id,
                filename: display_name.clone(),
                downloaded,
                total: total_opt,
            });
            (repaint)();
            last_emit_bytes = downloaded;
            last_emit_at = Instant::now();
        }
    }

    let Some(mut w) = writer else {
        return Err("Tệp tải về rỗng (0 byte).".to_string());
    };
    if downloaded == 0 {
        drop(w);
        return Err("Tệp tải về rỗng (0 byte).".to_string());
    }
    if !is_json_ext(resolved_ext.as_deref())
        && downloaded <= 4096
        && looks_like_zalo_json_error(&head_sniff)
    {
        drop(w);
        return Err("Máy chủ Zalo trả về lỗi JSON thay vì tệp đính kèm.".to_string());
    }

    w.flush()
        .map_err(|e| format!("Lỗi ghi hoàn tất tệp xuống đĩa: {e}"))?;
    drop(w);

    crate::win_native::move_downloaded_file(&part_path, &final_path)?;
    cleanup.armed = false;

    let _ = event_tx.send(AppEvent::FileDownloadProgress {
        req_id,
        filename: display_name.clone(),
        downloaded,
        total: Some(total_opt.unwrap_or(downloaded).max(downloaded)),
    });
    (repaint)();

    if stage_dir_opt.is_some() {
        Ok(AppEvent::FileDownloadReadyForSaveAs {
            req_id,
            staged_path: final_path,
            filename: display_name,
            bytes: downloaded,
        })
    } else {
        Ok(AppEvent::FileDownloadCompleted {
            req_id,
            path: final_path,
            filename: display_name,
            bytes: downloaded,
        })
    }
}

fn handle_download_attached_file(
    ctx: &WorkerCtx,
    req_id: u64,
    url: String,
    suggested_name: String,
    dest_path: Option<PathBuf>,
) {
    if ctx.is_pin_locked() {
        ctx.emit(AppEvent::FileDownloadFailed {
            req_id,
            error: "Ứng dụng đang khóa PIN — vui lòng mở khóa trước khi tải tệp.".to_string(),
        });
        return;
    }
    if !is_safe_http_url(&url) {
        ctx.emit(AppEvent::FileDownloadFailed {
            req_id,
            error: "Liên kết tệp đính kèm không hợp lệ hoặc không an toàn.".to_string(),
        });
        return;
    }
    let cookie_jar = Arc::clone(&ctx.cookie_jar);
    let zpw_sek = ctx
        .session
        .as_ref()
        .map(|s| s.zpw_sek.clone())
        .unwrap_or_default();
    let event_tx = ctx.event_tx.clone();
    let repaint = Arc::clone(&ctx.repaint);

    tokio::spawn(async move {
        download_attached_file_core(
            req_id,
            url,
            suggested_name,
            dest_path,
            cookie_jar,
            zpw_sek,
            event_tx,
            repaint,
            true,
        )
        .await;
    });
}

fn handle_finalize_staged_download(
    ctx: &WorkerCtx,
    req_id: u64,
    staged_path: PathBuf,
    dest_path: PathBuf,
) {
    if ctx.is_pin_locked() {
        ctx.emit(AppEvent::FileDownloadFailed {
            req_id,
            error: "Ứng dụng đang khóa PIN.".to_string(),
        });
        return;
    }
    let event_tx = ctx.event_tx.clone();
    let repaint = Arc::clone(&ctx.repaint);
    tokio::spawn(async move {
        let res = tokio::task::spawn_blocking(move || -> Result<(PathBuf, String, u64), String> {
            let bytes = std::fs::metadata(&staged_path)
                .map_err(|e| format!("Không tìm thấy tệp tạm đã tải: {e}"))?
                .len();
            let stage_parent = staged_path.parent().map(Path::to_path_buf);
            crate::win_native::move_downloaded_file(&staged_path, &dest_path)?;
            if let Some(parent) = stage_parent {
                let expected_root = std::env::temp_dir().join("LVZ-Downloads");
                if parent.starts_with(&expected_root) {
                    let _ = std::fs::remove_dir(&parent);
                }
            }
            let filename = dest_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("download")
                .to_string();
            Ok((dest_path, filename, bytes))
        })
        .await;

        match res {
            Ok(Ok((path, filename, bytes))) => {
                let _ = event_tx.send(AppEvent::FileDownloadCompleted {
                    req_id,
                    path,
                    filename,
                    bytes,
                });
            }
            Ok(Err(error)) => {
                let _ = event_tx.send(AppEvent::FileDownloadFailed { req_id, error });
            }
            Err(e) => {
                let _ = event_tx.send(AppEvent::FileDownloadFailed {
                    req_id,
                    error: format!("Lỗi hoàn tất lưu tệp: {e}"),
                });
            }
        }
        (repaint)();
    });
}

fn sanitize_ai_temp_filename(raw: &str, req_id: u64) -> String {
    let base_name = std::path::Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file.bin");
    let cleaned: String = base_name
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        format!("zalo_file_{req_id}.bin")
    } else {
        format!("req_{req_id}_{trimmed}")
    }
}

fn handle_ai_remote_zalo_file(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    req_id: u64,
    url: String,
    filename: String,
    action: AiFileAction,
    target_lang: String,
) {
    if let Err(error) = ensure_ai_ready_for_request(ctx) {
        ctx.emit(AppEvent::AiTaskFailed { req_id, error });
        return;
    }
    if !is_safe_http_url(&url) {
        ctx.emit(AppEvent::AiTaskFailed {
            req_id,
            error: "Liên kết tệp Zalo không hợp lệ hoặc không an toàn.".to_string(),
        });
        return;
    }

    ctx.emit(AppEvent::AiTaskStatus {
        req_id,
        message: format!("Đang tải tệp \"{filename}\" từ Zalo để AI xử lý..."),
    });
    let zalo_http = ctx.http.clone();
    let safe_http = ctx.safe_public_http.clone();
    let itx = internal_tx.clone();
    let etx = ctx.event_tx.clone();
    let repaint = Arc::clone(&ctx.repaint);

    tokio::spawn(async move {
        const MAX_REMOTE_AI_FILE_BYTES: usize = 24 * 1024 * 1024;
        let bytes = match download_forward_media_bytes(
            &zalo_http,
            &safe_http,
            &url,
            MAX_REMOTE_AI_FILE_BYTES,
        )
        .await
        {
            Ok(b) => b,
            Err(error) => {
                let _ = etx.send(AppEvent::AiTaskFailed { req_id, error });
                (repaint)();
                return;
            }
        };

        let dir = std::env::temp_dir().join("LVZ-AI-Files");
        let dest = dir.join(sanitize_ai_temp_filename(&filename, req_id));
        let write_dest = dest.clone();
        let write_res = tokio::task::spawn_blocking(move || -> Result<(), String> {
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("Không tạo được thư mục tạm AI: {e}"))?;
            std::fs::write(&write_dest, &bytes)
                .map_err(|e| format!("Không lưu được tệp tạm để phân tích AI: {e}"))?;
            Ok(())
        })
        .await;

        match write_res {
            Ok(Ok(())) => {
                let _ = itx.send(InternalMsg::AiRemoteFileReady {
                    req_id,
                    path: dest,
                    filename,
                    action,
                    target_lang,
                });
            }
            Ok(Err(error)) => {
                let _ = etx.send(AppEvent::AiTaskFailed { req_id, error });
                (repaint)();
            }
            Err(e) => {
                let _ = etx.send(AppEvent::AiTaskFailed {
                    req_id,
                    error: format!("Lỗi lưu tệp tạm AI: {e}"),
                });
                (repaint)();
            }
        }
    });
}

fn handle_send_ai_task(ctx: &mut WorkerCtx, launch: AiTaskLaunch) {
    if let Err(error) = ensure_ai_ready_for_request(ctx) {
        ctx.emit(AppEvent::AiTaskFailed {
            req_id: launch.req_id,
            error,
        });
        return;
    }

    let conv_messages: Vec<Value> = if let Some(ref cid) = launch.zalo_conv_id {
        let msgs = ctx
            .storage
            .lock()
            .ok()
            .and_then(|st| st.load_messages(cid, 120).ok())
            .unwrap_or_default();
        let useful: Vec<ChatMessage> = msgs
            .into_iter()
            .filter(|m| !m.content.trim().is_empty())
            .collect();
        format_zalo_messages_for_ai(&useful)
    } else {
        Vec::new()
    };

    if matches!(
        launch.mode,
        AiChatMode::SummarizeChat | AiChatMode::TranslateChat
    ) && conv_messages.is_empty()
    {
        ctx.emit(AppEvent::AiTaskFailed {
            req_id: launch.req_id,
            error: "Cuộc trò chuyện này chưa có tin nhắn cục bộ — hãy mở chat hoặc đồng bộ trước khi nhờ AI phân tích."
                .to_string(),
        });
        return;
    }

    let use_chat_history = matches!(
        launch.mode,
        AiChatMode::Chat | AiChatMode::WebSearch | AiChatMode::CreateFile
    );
    let history: Vec<Value> = if use_chat_history {
        ctx.storage
            .lock()
            .ok()
            .and_then(|st| st.load_ai_messages(16).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|m| !m.is_error && !m.streaming && !m.content.trim().is_empty())
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|m| {
                let content: String = m.content.chars().take(2400).collect();
                json!({
                    "role": if m.role == "assistant" { "assistant" } else { "user" },
                    "content": content,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let display_prompt = if !launch.prompt.trim().is_empty() {
        launch.prompt.clone()
    } else {
        match launch.mode {
            AiChatMode::ReadFile => format!("Đọc và tóm tắt tệp: {}", launch.attachment_name),
            AiChatMode::TranslateFile => {
                format!("Dịch tệp {} sang {}", launch.attachment_name, launch.target_lang)
            }
            AiChatMode::SummarizeChat => {
                format!("Tóm tắt đoạn chat: {}", launch.zalo_conv_title)
            }
            AiChatMode::TranslateChat => format!(
                "Dịch đoạn chat \"{}\" sang {}",
                launch.zalo_conv_title, launch.target_lang
            ),
            _ => launch.mode.display_label().to_string(),
        }
    };

    let now = now_ms();
    let user_record = AiMessageRecord {
        id: format!("ai_u_{}_{}", launch.req_id, now),
        role: "user".to_string(),
        mode: launch.mode.as_rpc_str().to_string(),
        content: display_prompt,
        attachment_name: launch.attachment_name.clone(),
        attachment_path: launch
            .attachment_path
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        image_path: String::new(),
        file_path: String::new(),
        file_name: String::new(),
        file_size: 0,
        citations: Vec::new(),
        timestamp_ms: now,
        is_error: false,
        streaming: false,
    };

    let assistant_placeholder = AiMessageRecord {
        id: format!("ai_a_{}_{}", launch.req_id, now + 1),
        role: "assistant".to_string(),
        mode: launch.mode.as_rpc_str().to_string(),
        content: String::new(),
        attachment_name: String::new(),
        attachment_path: String::new(),
        image_path: String::new(),
        file_path: String::new(),
        file_name: String::new(),
        file_size: 0,
        citations: Vec::new(),
        timestamp_ms: now + 1,
        is_error: false,
        streaming: true,
    };

    if let Ok(st) = ctx.storage.lock() {
        let _ = st.upsert_ai_message(&user_record);
    }
    ctx.ai_active_streaming
        .insert(launch.req_id, assistant_placeholder);
    ctx.emit(AppEvent::AiTaskStarted {
        record: Box::new(user_record),
    });

    let rpc = json!({
        "cmd": "run_task",
        "req_id": launch.req_id,
        "mode": launch.mode.as_rpc_str(),
        "prompt": launch.prompt,
        "history": history,
        "attachment_path": launch.attachment_path.map(|p| p.to_string_lossy().to_string()),
        "target_lang": launch.target_lang,
        "export_format": launch.export_format,
        "export_filename": launch.export_filename,
        "conv_title": launch.zalo_conv_title,
        "conv_messages": conv_messages,
    });
    if let Err(error) = ctx.ai_bridge.send_rpc(&rpc) {
        ctx.ai_active_streaming.remove(&launch.req_id);
        ctx.emit(AppEvent::AiTaskFailed {
            req_id: launch.req_id,
            error,
        });
    }
}

fn handle_ai_bridge_event(ctx: &mut WorkerCtx, ev: AiBridgeEvent) {
    match ev {
        AiBridgeEvent::Ready(ver) => {
            ctx.log(format!("[AI] LVZ-AI runtime ready (version={ver})"));
        }
        AiBridgeEvent::Configured => {
            ctx.log("[AI] LVZ-AI runtime configured");
        }
        AiBridgeEvent::ModelsLoaded { req_id, models } => {
            if req_id == 0 || req_id == ctx.ai_model_req_id {
                ctx.emit(AppEvent::AiModelsLoaded { models });
            }
        }
        AiBridgeEvent::ModelsError { req_id, error } => {
            if req_id == 0 || req_id == ctx.ai_model_req_id {
                ctx.emit(AppEvent::AiModelsFailed { error });
            }
        }
        AiBridgeEvent::TaskStatus { req_id, message } => {
            ctx.emit(AppEvent::AiTaskStatus { req_id, message });
        }
        AiBridgeEvent::TaskDelta { req_id, delta } => {
            if let Some(rec) = ctx.ai_active_streaming.get_mut(&req_id) {
                rec.content.push_str(&delta);
            }
            ctx.emit(AppEvent::AiTaskDelta { req_id, delta });
        }
        AiBridgeEvent::TaskDone {
            req_id,
            text,
            citations,
            image_path,
            file_path,
            file_name,
            file_size,
        } => {
            let mut rec = ctx.ai_active_streaming.remove(&req_id).unwrap_or_else(|| {
                let ts = now_ms();
                AiMessageRecord {
                    id: format!("ai_a_{req_id}_{ts}"),
                    role: "assistant".to_string(),
                    mode: "chat".to_string(),
                    content: String::new(),
                    attachment_name: String::new(),
                    attachment_path: String::new(),
                    image_path: String::new(),
                    file_path: String::new(),
                    file_name: String::new(),
                    file_size: 0,
                    citations: Vec::new(),
                    timestamp_ms: ts,
                    is_error: false,
                    streaming: false,
                }
            });
            rec.content = text;
            rec.citations = citations;
            rec.image_path = image_path;
            rec.file_path = file_path;
            rec.file_name = file_name;
            rec.file_size = file_size;
            rec.streaming = false;
            rec.is_error = false;
            rec.timestamp_ms = now_ms();
            if let Ok(st) = ctx.storage.lock() {
                let _ = st.upsert_ai_message(&rec);
            }
            ctx.emit(AppEvent::AiTaskCompleted {
                req_id,
                record: Box::new(rec),
            });
        }
        AiBridgeEvent::TaskError { req_id, error } => {
            ctx.ai_active_streaming.remove(&req_id);
            ctx.emit(AppEvent::AiTaskFailed { req_id, error });
        }
        AiBridgeEvent::Log(msg) => {
            ctx.log(format!("[AI] {msg}"));
        }
        AiBridgeEvent::Exited(reason) => {
            ctx.log(format!("[AI] {reason}"));
            let pending: Vec<u64> = ctx.ai_active_streaming.keys().copied().collect();
            for req_id in pending {
                ctx.ai_active_streaming.remove(&req_id);
                ctx.emit(AppEvent::AiTaskFailed {
                    req_id,
                    error: format!("Tiến trình LVZ-AI đã dừng: {reason}"),
                });
            }
        }
    }
}

enum InternalMsg {
    SelfProfileSynced {
        display_name: String,
        avatar_url: String,
        epoch: u64,
    },
    AutoRetrySessionLogin {
        attempt: u32,
        epoch: u64,
    },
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
    RefreshPinnedMessages {
        conv_id: String,
        peer_id: String,
        is_group: bool,
    },
    RefreshActivePinnedMessages,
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
    VoipControlReceived {
        ctrl: Value,
        epoch: u64,
    },
    CallRecvSignal {
        command: i64,
        data: Value,
        epoch: u64,
    },
    CallStartFailed {
        command: i64,
        call_id: Option<Value>,
        epoch: u64,
    },
    AiAddonDiscovered {
        result: Result<Option<AiAddonAssetInfo>, String>,
        manual: bool,
    },
    AiAddonInstalledReady {
        addon_path: PathBuf,
        version: String,
        sha256_verified: bool,
    },
    AiRemoteFileReady {
        req_id: u64,
        path: PathBuf,
        filename: String,
        action: AiFileAction,
        target_lang: String,
    },
}

fn handle_start_call(ctx: &mut WorkerCtx, conv_id: &str, peer_id: &str, is_video: bool) {
    let Some(sess) = ctx.session.clone() else {
        ctx.emit(AppEvent::ToastNotice {
            message: "Cần đăng nhập trước khi gọi điện.".to_string(),
            is_error: true,
        });
        return;
    };
    let peer_clean = peer_id.trim();
    if peer_clean.is_empty() || peer_clean == sess.uid || (!sess.send2me_id.is_empty() && peer_clean == sess.send2me_id) {
        ctx.emit(AppEvent::ToastNotice {
            message: "Không thể gọi cho cuộc trò chuyện này.".to_string(),
            is_error: true,
        });
        return;
    }
    if ctx.call_bridge.in_call() {
        ctx.emit(AppEvent::ToastNotice {
            message: "Đang trong một cuộc gọi khác.".to_string(),
            is_error: true,
        });
        return;
    }

    let (partner_name, partner_avatar) = ctx
        .storage
        .lock()
        .ok()
        .map(|st| {
            let conv_opt = st.get_conversation(conv_id);
            let (pname, pavt) = st.get_user_name_and_avatar(peer_clean);
            let name = conv_opt
                .as_ref()
                .map(|c| c.name.trim())
                .filter(|n| !n.is_empty() && *n != peer_clean)
                .map(str::to_string)
                .or(if pname.is_empty() { None } else { Some(pname) })
                .unwrap_or_else(|| peer_clean.to_string());
            let avt = conv_opt
                .as_ref()
                .map(|c| c.avatar_url.trim())
                .filter(|a| !a.is_empty())
                .map(str::to_string)
                .unwrap_or(pavt);
            (name, avt)
        })
        .unwrap_or_else(|| (peer_clean.to_string(), String::new()));

    ctx.update_call_bridge_init();
    let partner = CallPartner {
        id: peer_clean.to_string(),
        avatar: partner_avatar,
        name: partner_name.clone(),
    };
    let payload = build_make_call_payload(&[partner], false, is_video, None);
    if let Err(err) = ctx.call_bridge.send_and_start(payload) {
        ctx.log(format!("[CALL] StartCall error: {err}"));
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
    } else {
        ctx.active_call
            .on_outgoing_start(peer_clean, false, is_video, &sess.uid);
        ctx.log(format!(
            "[CALL] Initiating 1-1 {} call to {} ({})",
            if is_video { "video" } else { "audio" },
            partner_name,
            peer_clean
        ));
    }
}

fn handle_start_group_call(
    ctx: &mut WorkerCtx,
    conv_id: &str,
    peer_id: &str,
    is_video: bool,
    callee_ids: &[String],
) {
    let Some(sess) = ctx.session.clone() else {
        ctx.emit(AppEvent::ToastNotice {
            message: "Cần đăng nhập trước khi gọi nhóm.".to_string(),
            is_error: true,
        });
        return;
    };
    if ctx.call_bridge.in_call() {
        ctx.emit(AppEvent::ToastNotice {
            message: "Đang trong một cuộc gọi khác.".to_string(),
            is_error: true,
        });
        return;
    }

    let mut seen = HashSet::new();
    let mut chosen = Vec::new();
    for uid in callee_ids {
        let u = uid.trim();
        if u.is_empty() || u == sess.uid || !seen.insert(u.to_string()) {
            continue;
        }
        chosen.push(u.to_string());
        if chosen.len() >= 7 {
            break;
        }
    }
    if chosen.is_empty() {
        ctx.emit(AppEvent::ToastNotice {
            message: "Hãy chọn ít nhất 1 thành viên để gọi nhóm.".to_string(),
            is_error: true,
        });
        return;
    }

    let raw_gid = peer_id.trim().trim_start_matches('g').to_string();
    let (group_name, group_avatar, partners) = ctx
        .storage
        .lock()
        .ok()
        .map(|st| {
            let conv_opt = st.get_conversation(conv_id);
            let gname = conv_opt
                .as_ref()
                .map(|c| c.name.trim())
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| raw_gid.clone());
            let gavt = conv_opt
                .as_ref()
                .map(|c| c.avatar_url.trim().to_string())
                .unwrap_or_default();
            let list = chosen
                .iter()
                .map(|uid| {
                    let (uname, uavt) = st.get_user_name_and_avatar(uid);
                    CallPartner {
                        id: uid.clone(),
                        avatar: uavt,
                        name: if uname.is_empty() { uid.clone() } else { uname },
                    }
                })
                .collect::<Vec<_>>();
            (gname, gavt, list)
        })
        .unwrap_or_else(|| {
            let list = chosen
                .iter()
                .map(|uid| CallPartner {
                    id: uid.clone(),
                    avatar: String::new(),
                    name: uid.clone(),
                })
                .collect();
            (raw_gid.clone(), String::new(), list)
        });

    let group_info = GroupCallInfo {
        id: raw_gid.clone(),
        name: group_name.clone(),
        avatar: group_avatar,
        max_users: 8,
    };

    ctx.update_call_bridge_init();
    let payload = build_make_call_payload(&partners, true, is_video, Some(&group_info));
    if let Err(err) = ctx.call_bridge.send_and_start(payload) {
        ctx.log(format!("[CALL] StartGroupCall error: {err}"));
        ctx.emit(AppEvent::ToastNotice {
            message: err,
            is_error: true,
        });
    } else {
        ctx.active_call
            .on_outgoing_start(&raw_gid, true, is_video, &sess.uid);
        ctx.log(format!(
            "[CALL] Initiating group {} call to {} ({} members)",
            if is_video { "video" } else { "audio" },
            group_name,
            partners.len()
        ));
    }
}

fn handle_incoming_voip_control(ctx: &mut WorkerCtx, ctrl: &Value) {
    let Some(wire_msg) = prepare_voip_control_payload(ctrl, ctx.call_bridge.in_call(), now_ms()) else {
        return;
    };
    let act = wire_msg["data"]["act"].as_str().unwrap_or("").to_string();
    let is_incoming_req = act == "request" || act == "group_request";
    if is_incoming_req {
        let inner = &wire_msg["data"]["data"];
        let caller_uid = inner
            .get("uidN")
            .or_else(|| inner.get("callerId"))
            .or_else(|| inner.get("userId"))
            .map(val_to_str)
            .unwrap_or_default();
        let caller_name = ctx
            .storage
            .lock()
            .ok()
            .and_then(|st| st.get_user_name(&caller_uid))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                inner
                    .get("dName")
                    .or_else(|| inner.get("name"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.trim().to_string())
            })
            .unwrap_or_else(|| {
                if caller_uid.is_empty() {
                    "Liên hệ Zalo".to_string()
                } else {
                    caller_uid.clone()
                }
            });
        let call_type = inner
            .get("callType")
            .or_else(|| inner.get("type"))
            .and_then(val_to_i64)
            .unwrap_or(0);
        let is_video = matches!(call_type, 3 | 6);
        let is_group = act == "group_request" || matches!(call_type, 5 | 6);
        let body = match (is_group, is_video) {
            (true, true) => format!("{caller_name} đang gọi video nhóm cho bạn"),
            (true, false) => format!("{caller_name} đang gọi thoại nhóm cho bạn"),
            (false, true) => format!("{caller_name} đang gọi video cho bạn"),
            (false, false) => format!("{caller_name} đang gọi thoại cho bạn"),
        };

        ctx.update_call_bridge_init();
        if let Err(err) = ctx.call_bridge.send_and_start(wire_msg.clone()) {
            ctx.log(format!("[CALL] Incoming VoIP control failed ({act}): {err}"));
            if !ctx.call_bridge.is_running() {
                ctx.active_call.clear();
            }
            ctx.emit(AppEvent::ToastNotice {
                message: err,
                is_error: true,
            });
        } else {
            ctx.active_call.on_incoming_voip_control(&wire_msg);
            let call_conv_id = if is_group {
                inner
                    .get("groupId")
                    .or_else(|| inner.get("grid"))
                    .map(val_to_str)
                    .map(|g| canonical_conv_id(&g, true))
                    .unwrap_or_default()
            } else if !caller_uid.is_empty() {
                canonical_conv_id(&caller_uid, false)
            } else {
                String::new()
            };
            ctx.emit(AppEvent::NotifyUser {
                conv_id: call_conv_id,
                category: NotificationCategory::IncomingCall,
                title: "Cuộc gọi Zalo đến".to_string(),
                body,
            });
        }
    } else {
        ctx.active_call.on_incoming_voip_control(&wire_msg);
        let _ = ctx.call_bridge.send_if_running(wire_msg);
    }
}

fn handle_call_bridge_event(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    ev: CallBridgeEvent,
) {
    match ev {
        CallBridgeEvent::NativeReady => {
            ctx.log("[CALL] ZaloCall.exe native-ready");
        }
        CallBridgeEvent::DeviceListReceived(dev) => {
            let mic = dev
                .get("defaultAudInputDevice")
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            let spk = dev
                .get("defaultAudOutputDevice")
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            let cam = dev
                .get("defaultVidDevice")
                .and_then(|d| d.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("none");
            ctx.log(format!("[CALL] Devices: mic='{mic}', spk='{spk}', cam='{cam}'"));
        }
        CallBridgeEvent::Log(line) => {
            ctx.log(line);
        }
        CallBridgeEvent::CallStateChanged { in_call, raw_state } => {
            ctx.call_bridge.set_in_call(in_call);
            if !in_call {
                ctx.active_call.clear();
            }
            let summary = if in_call {
                match raw_state.as_str() {
                    "calling" | "dialing" => "Đang đổ chuông...".to_string(),
                    "ringing" | "incoming" => "Có cuộc gọi đến...".to_string(),
                    _ => format!("Đang trong cuộc gọi ({raw_state})"),
                }
            } else {
                String::new()
            };
            ctx.emit(AppEvent::CallStatusChanged {
                available: ctx.call_bridge.is_available(),
                in_call,
                summary,
            });
        }
        CallBridgeEvent::SendSignal { command, data } => {
            ctx.active_call.on_send_signal(command, &data);
            if let Some(sess) = ctx.session.clone() {
                let is_hangup = is_hangup_signal_cmd(command, &data);
                let job = VoiceCallSignalJob {
                    deps: ctx.deps(),
                    session: sess,
                    internal_tx: internal_tx.clone(),
                    command,
                    data,
                    forward_recv_signal: true,
                    exempt_session_abort: is_hangup,
                    retry_transient: is_hangup,
                    done_tx: None,
                };
                if is_hangup {
                    tokio::spawn(async move {
                        execute_voicecall_signal(
                            job.deps,
                            job.session,
                            job.internal_tx,
                            job.command,
                            job.data,
                            job.forward_recv_signal,
                            job.exempt_session_abort,
                            job.retry_transient,
                        )
                        .await;
                    });
                } else if ctx.call_signal_tx.send(job).is_err() {
                    ctx.log(format!(
                        "[CALL] Dropped sendSignal cmd={command}: signal queue closed"
                    ));
                }
            } else {
                ctx.log(format!("[CALL] Dropped sendSignal cmd={command}: logged out"));
            }
        }
        CallBridgeEvent::Request { command, data } => match command.as_str() {
            "getAliasName" => {
                let noised_id = data.get("noisedId").map(val_to_str).unwrap_or_default();
                let alias_name = ctx
                    .storage
                    .lock()
                    .ok()
                    .and_then(|st| st.get_user_name(&noised_id))
                    .unwrap_or_default();
                let _ = ctx.call_bridge.send_if_running(json!({
                    "type": "response",
                    "command": "getAliasName",
                    "data": {
                        "noisedId": noised_id,
                        "aliasName": alias_name,
                    }
                }));
            }
            "serverTime" => {
                let _ = ctx.call_bridge.send_if_running(json!({
                    "type": "response",
                    "command": "serverTime",
                    "data": {
                        "timestamp": now_ms(),
                    }
                }));
            }
            "popup" => {
                let header = data.get("header").and_then(|v| v.as_str()).unwrap_or("").trim();
                let content = data.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
                let msg = match (header.is_empty(), content.is_empty()) {
                    (false, false) => format!("{header}: {content}"),
                    (false, true) => header.to_string(),
                    (true, false) => content.to_string(),
                    (true, true) => "Thông báo cuộc gọi từ ZaloCall".to_string(),
                };
                ctx.emit(AppEvent::ToastNotice {
                    message: msg,
                    is_error: false,
                });
            }
            "addUser" | "addFriend" => {
                let _ = ctx.call_bridge.send_if_running(json!({
                    "type": "response",
                    "command": "addUser",
                    "data": {
                        "groupId": Value::Null,
                        "calleeIds": [],
                    }
                }));
                ctx.emit(AppEvent::ToastNotice {
                    message: "Hãy chọn thành viên từ hộp thoại Gọi nhóm trong LVZ.".to_string(),
                    is_error: false,
                });
            }
            other => {
                ctx.log(format!("[CALL] ZaloCall request: {other}"));
            }
        },
        CallBridgeEvent::Exited { reason } => {
            ctx.call_bridge.set_in_call(false);
            ctx.active_call.clear();
            ctx.log(format!("[CALL] ZaloCall.exe exited ({reason})"));
            ctx.emit(AppEvent::CallStatusChanged {
                available: ctx.call_bridge.is_available(),
                in_call: false,
                summary: String::new(),
            });
        }
    }
}

fn is_hangup_signal_cmd(command: i64, data: &Value) -> bool {
    matches!(command, 405 | 409 | 12437 | 12438)
        || (command == 402
            && data
                .get("status")
                .and_then(val_to_i64)
                .is_some_and(|s| s != 0))
}

async fn handle_end_call(
    ctx: &mut WorkerCtx,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    wait_for_remote: bool,
) {
    let zalo_handles_connected_group = !wait_for_remote && ctx.call_bridge.is_running();
    let end_msg = json!({
        "type": "request",
        "command": "endCall",
        "data": null,
    });

    if let Some((cmd, data)) = ctx
        .active_call
        .take_hangup_signal(zalo_handles_connected_group)
    {
        if let Some(sess) = ctx.session.clone() {
            ctx.log(format!(
                "[CALL] Sending remote hangup signal cmd={cmd} before local endCall"
            ));
            let (done_tx, done_rx) = if wait_for_remote {
                let (tx, rx) = oneshot::channel();
                (Some(tx), Some(rx))
            } else {
                (None, None)
            };
            let deps = ctx.deps();
            let itx = internal_tx.clone();
            // Dispatch hangup directly in its own task using captured HTTP/session snapshot
            // so stalled non-hangup queue entries or Logout epoch bumps never drop teardown.
            tokio::spawn(async move {
                execute_voicecall_signal(deps, sess, itx, cmd, data, false, true, true).await;
                if let Some(tx) = done_tx {
                    let _ = tx.send(());
                }
            });
            let _ = ctx.call_bridge.send_if_running(end_msg);
            if let Some(rx) = done_rx {
                let _ = tokio::time::timeout(Duration::from_millis(2200), rx).await;
            }
            return;
        }
    }

    let _ = ctx.call_bridge.send_if_running(end_msg);
}

async fn send_voicecall_http_once(
    deps: &WorkerDeps,
    session: &SessionInfo,
    url: &str,
    enc: &str,
) -> Result<Value, (String, bool)> {
    let resp = deps
        .http
        .get(url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", session.api_type().to_string()),
            ("params", enc.to_string()),
        ])
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| (format!("HTTP error: {e}"), true))?;

    if !resp.status().is_success() {
        let retryable = resp.status().is_server_error()
            || matches!(resp.status().as_u16(), 408 | 429);
        return Err((format!("HTTP {}", resp.status()), retryable));
    }

    let body = resp
        .text()
        .await
        .map_err(|e| (format!("Read error: {e}"), true))?;
    let root: Value =
        serde_json::from_str(&body).map_err(|e| (format!("JSON error: {e}"), false))?;

    let outer_ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if outer_ec != 0 {
        let em = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let msg = format!("outer error_code={outer_ec} {em}").trim().to_string();
        return Err((msg, outer_ec == 112 || outer_ec == -112));
    }

    match root.get("data") {
        Some(Value::String(enc_s)) if !enc_s.trim().is_empty() => {
            let dec = session_decode_aes(&session.zpw_enk, enc_s)
                .map_err(|e| (format!("Decrypt error: {e}"), false))?;
            let inner: Value =
                serde_json::from_str(&dec).map_err(|e| (format!("Inner JSON error: {e}"), false))?;
            let inner_ec = inner.get("error_code").and_then(val_to_i64).unwrap_or(0);
            if inner_ec != 0 {
                let em = inner
                    .get("error_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let msg = format!("error_code={inner_ec} {em}").trim().to_string();
                return Err((msg, inner_ec == 112 || inner_ec == -112));
            }
            Ok(inner.get("data").cloned().unwrap_or(Value::Null))
        }
        Some(other) => Ok(other.clone()),
        None => Ok(Value::Null),
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_voicecall_signal(
    deps: WorkerDeps,
    session: SessionInfo,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    command: i64,
    data: Value,
    forward_recv_signal: bool,
    exempt_session_abort: bool,
    retry_transient: bool,
) {
    let (path, payload) = match build_voicecall_signal_request(command, &data, &session.imei) {
        Ok(v) => v,
        Err(e) => {
            deps.log(format!("[CALL] sendSignal cmd={command} skipped: {e}"));
            return;
        }
    };
    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(e) => e,
        Err(e) => {
            deps.log(format!("[CALL] sendSignal cmd={command} encrypt err: {e}"));
            return;
        }
    };
    let domain = session.domain_for("voice_call", DEFAULT_VOICE_CALL_DOMAIN);
    let url = format!("{domain}{path}");

    if !exempt_session_abort && !deps.is_current_session() {
        return;
    }

    let mut res = send_voicecall_http_once(&deps, &session, &url, &enc).await;
    if retry_transient {
        for delay_ms in [250_u64, 600] {
            let Err((_, true)) = res else {
                break;
            };
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if !exempt_session_abort && !deps.is_current_session() {
                return;
            }
            res = send_voicecall_http_once(&deps, &session, &url, &enc).await;
        }
    }

    match res {
        Ok(resp_data) => {
            if exempt_session_abort || deps.is_current_session() {
                deps.log(format!("[CALL] sendSignal cmd={command} ({path}) ok"));
            }
            if forward_recv_signal && deps.is_current_session() {
                let _ = internal_tx.send(InternalMsg::CallRecvSignal {
                    command,
                    data: resp_data,
                    epoch: deps.captured_epoch,
                });
            }
        }
        Err((last_err, retryable)) if command == 406 && retryable && deps.is_current_session() => {
            deps.log(format!(
                "[CALL] sendSignal cmd={command} ({path}) attempt 1 failed ({last_err}), retrying in background..."
            ));
            tokio::spawn(async move {
                let mut final_err = last_err;
                for delay_ms in [2000_u64, 5000, 10000] {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    if !deps.is_current_session() {
                        return;
                    }
                    match send_voicecall_http_once(&deps, &session, &url, &enc).await {
                        Ok(resp_data) => {
                            if deps.is_current_session() {
                                deps.log(format!("[CALL] sendSignal cmd={command} ({path}) ok"));
                                if forward_recv_signal {
                                    let _ = internal_tx.send(InternalMsg::CallRecvSignal {
                                        command,
                                        data: resp_data,
                                        epoch: deps.captured_epoch,
                                    });
                                }
                            }
                            return;
                        }
                        Err((err, still_retryable)) => {
                            final_err = err;
                            if !still_retryable {
                                break;
                            }
                        }
                    }
                }
                deps.log(format!(
                    "[CALL] sendSignal cmd={command} ({path}) failed: {final_err}"
                ));
            });
        }
        Err((last_err, _)) => {
            deps.log(format!(
                "[CALL] sendSignal cmd={command} ({path}) failed: {last_err}"
            ));
            if matches!(command, 401 | 416 | 12433 | 12434) && deps.is_current_session() {
                let call_id = data
                    .get("callId")
                    .or_else(|| data.get("call_id"))
                    .cloned();
                let _ = internal_tx.send(InternalMsg::CallStartFailed {
                    command,
                    call_id,
                    epoch: deps.captured_epoch,
                });
                deps.emit_if_current(AppEvent::ToastNotice {
                    message: format!("Không gửi được tín hiệu cuộc gọi ({last_err})."),
                    is_error: true,
                });
            }
        }
    }
}

fn spawn_image_fetch(deps: &WorkerDeps, url: String, is_avatar: bool) {
    let clean = url.trim().to_string();
    let (http_url, _, _) = parse_sprite_meta(&clean);
    if !is_safe_http_url(http_url) {
        deps.emit_if_current(AppEvent::ImageFailed {
            url: clean,
            reason: "URL ảnh không hợp lệ.".to_string(),
        });
        return;
    }
    let key = format!("{}:{}", if is_avatar { "avt" } else { "med" }, clean);
    {
        let Ok(mut set) = deps.img_inflight.lock() else {
            deps.emit_if_current(AppEvent::ImageFailed {
                url: clean,
                reason: "Lỗi hàng đợi tải ảnh.".to_string(),
            });
            return;
        };
        if !set.insert(key.clone()) {
            return;
        }
    }

    let deps = deps.clone();
    tokio::spawn(async move {
        let _inflight_guard = InflightKeyGuard {
            set: deps.img_inflight.clone(),
            key,
        };
        let _permit = deps.img_sem.clone().acquire_owned().await;
        if !deps.is_current_session() {
            deps.emit(AppEvent::ImageFailed {
                url: clean,
                reason: "Phiên làm việc đã thay đổi.".to_string(),
            });
            return;
        }
        match load_or_fetch_image(&deps.http, &deps.safe_public_http, &clean, is_avatar).await {
            Ok((w, h, rgba)) => {
                deps.emit_if_current(AppEvent::ImageReady {
                    url: clean,
                    width: w,
                    height: h,
                    rgba,
                    is_avatar,
                });
            }
            Err(err) => {
                deps.log(format!(
                    "[IMG] Failed ({}): {err}",
                    safe_url_diag_str(&clean)
                ));
                deps.emit_if_current(AppEvent::ImageFailed {
                    url: clean,
                    reason: err,
                });
            }
        }
    });
}

pub fn is_jxl_url(u: &str) -> bool {
    let path = u
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.ends_with(".jxl") || path.contains("/jxl/") || path.ends_with("/jxl")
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
    let base_low = base.to_ascii_lowercase();
    if base_low.ends_with(".jxl") {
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
        return cands;
    }
    if base_low.contains("/jxl/") {
        let mut cands = Vec::with_capacity(4);
        if let Some(jpg_seg) = replace_jxl_segment(base, "/jpg/") {
            cands.push(format!("{jpg_seg}{rest}"));
            cands.push(format!("{jpg_seg}.jpg{rest}"));
        }
        if let Some(slash_seg) = replace_jxl_segment(base, "/") {
            cands.push(format!("{slash_seg}{rest}"));
            cands.push(format!("{slash_seg}.jpg{rest}"));
        }
        return cands;
    }
    Vec::new()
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

fn jpg_fallback_candidates(u: &str) -> Vec<String> {
    if let Some(exact) = jpg_to_jxl_fallback(u) {
        return vec![exact];
    }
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
        return Vec::new();
    };
    let lower_stem = stem.to_ascii_lowercase();
    let mut out = Vec::new();
    for seg in ["/gr/", "/no/"] {
        if let Some(idx) = lower_stem.find(seg) {
            let mut jxl_seg = String::with_capacity(base.len() + 8);
            jxl_seg.push_str(&stem[..idx + seg.len()]);
            jxl_seg.push_str("jxl/");
            jxl_seg.push_str(&stem[idx + seg.len()..]);
            out.push(format!("{jxl_seg}.jxl{rest}"));
            out.push(format!("{jxl_seg}{rest}"));
            out.push(format!("{stem}.jxl{rest}"));
            break;
        }
    }
    out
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
        for jxl_u in jpg_fallback_candidates(url) {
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

const MAX_DECODE_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_DECODE_IMAGE_DIM: u32 = 16_384;
const MAX_DECODE_IMAGE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

fn decode_jxl_bytes(bytes: &[u8]) -> Result<DynamicImage, String> {
    let decoder = JxlDecoder::new(Cursor::new(bytes))
        .map_err(|e| format!("jxl init err: {e}"))?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || (w as u64).saturating_mul(h as u64) > MAX_DECODE_IMAGE_PIXELS {
        return Err(format!("jxl dimensions out of bounds: {w}x{h}"));
    }
    DynamicImage::from_decoder(decoder).map_err(|e| format!("jxl decode err: {e}"))
}

fn decode_standard_image_with_limits(bytes: &[u8]) -> Result<DynamicImage, String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("img probe err: {e}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_DIM);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_DIM);
    limits.max_alloc = Some(MAX_DECODE_IMAGE_ALLOC_BYTES);
    reader.limits(limits.clone());

    let mut decoder = reader
        .into_decoder()
        .map_err(|e| format!("img decoder err: {e}"))?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || w > MAX_DECODE_IMAGE_DIM
        || h > MAX_DECODE_IMAGE_DIM
        || (w as u64).saturating_mul(h as u64) > MAX_DECODE_IMAGE_PIXELS
    {
        return Err(format!("img dimensions out of bounds: {w}x{h}"));
    }
    limits
        .reserve(decoder.total_bytes())
        .map_err(|e| format!("img limits err: {e}"))?;
    let orientation = decoder
        .orientation()
        .unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| format!("img decode err: {e}"))?;
    if orientation != Orientation::NoTransforms {
        img.apply_orientation(orientation);
    }
    Ok(img)
}

fn decode_image_bytes(bytes: &[u8]) -> Result<DynamicImage, String> {
    if bytes.is_empty() {
        return Err("img decode err: empty 0-byte payload".to_string());
    }
    if is_jxl_bytes(bytes) {
        return decode_jxl_bytes(bytes);
    }
    match decode_standard_image_with_limits(bytes) {
        Ok(img) => Ok(img),
        Err(img_err) => {
            decode_jxl_bytes(bytes).map_err(|jxl_err| format!("{img_err} ({jxl_err})"))
        }
    }
}

fn validate_image_content_type(ct_opt: Option<&str>) -> Result<(), String> {
    let Some(ct) = ct_opt else {
        return Ok(());
    };
    let ct_low = ct.trim().to_ascii_lowercase();
    if ct_low.starts_with("text/")
        || ct_low.starts_with("video/")
        || ct_low.starts_with("audio/")
        || ct_low.contains("json")
        || ct_low.contains("html")
        || ct_low.contains("application/pdf")
        || ct_low.contains("application/zip")
        || ct_low.contains("application/x-zip")
        || ct_low.contains("application/x-rar")
        || ct_low.contains("application/x-7z")
        || ct_low.contains("application/xml")
    {
        return Err(format!("non-image content-type: {ct}"));
    }
    Ok(())
}

enum ImgFetchErr {
    Transport { host: String, msg: String },
    Transient(String),
    NotFound(String),
    Other(String),
}

async fn fetch_image_bytes(
    zalo_http: &reqwest::Client,
    safe_public_http: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), ImgFetchErr> {
    if !is_safe_http_url(url) {
        return Err(ImgFetchErr::Other("invalid image URL".to_string()));
    }
    if !is_allowed_zalo_cookie_url(url) {
        let fetched = fetch_bounded_public_bytes_with_meta(
            safe_public_http,
            url,
            max_bytes,
            5,
            false,
            Duration::from_secs(15),
            validate_image_content_type,
        )
        .await
        .map_err(|e| match e {
            BoundedFetchErr::Transport { host, msg } => ImgFetchErr::Transport { host, msg },
            BoundedFetchErr::HttpStatus(st)
                if st == reqwest::StatusCode::NOT_FOUND || st == reqwest::StatusCode::GONE =>
            {
                ImgFetchErr::NotFound(format!("img HTTP {st}"))
            }
            BoundedFetchErr::HttpStatus(st) if matches!(st.as_u16(), 429 | 502 | 503 | 504) => {
                ImgFetchErr::Transient(format!("img HTTP {st}"))
            }
            BoundedFetchErr::HttpStatus(st) => ImgFetchErr::Other(format!("img HTTP {st}")),
            BoundedFetchErr::Other(msg) => ImgFetchErr::Other(msg),
        })?;
        if fetched.bytes.is_empty() {
            return Err(ImgFetchErr::Other("img empty 0-byte response".to_string()));
        }
        return Ok((fetched.bytes, fetched.content_type));
    }

    let host_label = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
        .unwrap_or_default();
    let resp = zalo_http
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("{e}");
            let low = msg.to_ascii_lowercase();
            let is_dns_fail = low.contains("no such host")
                || low.contains("os error 11001")
                || low.contains("failed to lookup");
            if e.is_connect() && is_dns_fail {
                ImgFetchErr::Transport {
                    host: host_label.clone(),
                    msg: format!("img http connect err: {e}"),
                }
            } else {
                ImgFetchErr::Transient(format!("img http err: {e}"))
            }
        })?;
    let status = resp.status();
    if !status.is_success() {
        let msg = format!("img HTTP {status}");
        return if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
            Err(ImgFetchErr::NotFound(msg))
        } else if matches!(status.as_u16(), 429 | 502 | 503 | 504) {
            Err(ImgFetchErr::Transient(msg))
        } else {
            Err(ImgFetchErr::Other(msg))
        };
    }
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    validate_image_content_type(content_type.as_deref()).map_err(ImgFetchErr::Other)?;
    let bytes = read_response_bounded(resp, max_bytes, None)
        .await
        .map_err(|e| {
            if e.contains("exceeds") {
                ImgFetchErr::Other("img exceeds 15 MB limit".to_string())
            } else {
                ImgFetchErr::Other(format!("img read err: {e}"))
            }
        })?;
    if bytes.is_empty() {
        return Err(ImgFetchErr::Other("img empty 0-byte response".to_string()));
    }
    Ok((bytes, content_type))
}

async fn fetch_and_decode_image(
    zalo_http: &reqwest::Client,
    safe_public_http: &reqwest::Client,
    url: &str,
) -> Result<DynamicImage, String> {
    const MAX_IMG_BYTES: usize = 15 * 1024 * 1024;
    let candidates = image_fetch_candidates(url);
    let mut non_404_err: Option<String> = None;
    let mut last_404_err: Option<String> = None;
    let mut failed_transport_hosts: HashSet<String> = HashSet::new();

    for (idx, cand_url) in candidates.iter().enumerate() {
        let cand_host = url::Url::parse(cand_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_end_matches('.').to_ascii_lowercase()))
            .unwrap_or_default();
        if !cand_host.is_empty() && failed_transport_hosts.contains(&cand_host) {
            continue;
        }
        for attempt in 0..2 {
            match fetch_image_bytes(zalo_http, safe_public_http, cand_url, MAX_IMG_BYTES).await {
                Ok((bytes, ct_opt)) => {
                    let byte_len = bytes.len();
                    let magic_hex: String =
                        bytes.iter().take(8).map(|b| format!("{b:02x}")).collect();
                    match tokio::task::spawn_blocking(move || decode_image_bytes(&bytes)).await {
                        Ok(Ok(img)) => return Ok(img),
                        Ok(Err(e)) => {
                            if non_404_err.is_none() {
                                non_404_err = Some(format!(
                                    "cand#{idx} ct={} len={byte_len} magic={magic_hex}: {e}",
                                    ct_opt.as_deref().unwrap_or("<none>")
                                ));
                            }
                        }
                        Err(e) => {
                            if non_404_err.is_none() {
                                non_404_err = Some(format!("cand#{idx} img decode join: {e}"));
                            }
                        }
                    }
                    break;
                }
                Err(ImgFetchErr::Transient(msg)) => {
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        continue;
                    }
                    if non_404_err.is_none() {
                        non_404_err = Some(format!("cand#{idx} {msg}"));
                    }
                    break;
                }
                Err(ImgFetchErr::Transport { host, msg }) => {
                    if !host.is_empty() {
                        failed_transport_hosts.insert(host);
                    }
                    if non_404_err.is_none() {
                        non_404_err = Some(format!("cand#{idx} {msg}"));
                    }
                    break;
                }
                Err(ImgFetchErr::NotFound(e)) => {
                    if last_404_err.is_none() {
                        last_404_err = Some(format!("cand#{idx} {e}"));
                    }
                    break;
                }
                Err(ImgFetchErr::Other(e)) => {
                    if non_404_err.is_none() {
                        non_404_err = Some(format!("cand#{idx} {e}"));
                    }
                    break;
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
    let emit_failed = |target: String, err: &str| {
        deps.emit_if_current(AppEvent::FullImageFailed {
            url: target,
            error: err.to_string(),
        });
    };
    let (http_url, _, _) = parse_sprite_meta(&clean);
    if !is_safe_http_url(http_url) {
        emit_failed(clean.clone(), "URL ảnh không hợp lệ.");
        if url != clean {
            emit_failed(url, "URL ảnh không hợp lệ.");
        }
        return;
    }
    let key = format!("full:{clean}");
    {
        let Ok(mut map) = deps.full_img_waiters.lock() else {
            emit_failed(clean.clone(), "Lỗi hàng đợi tải ảnh đầy đủ.");
            if url != clean {
                emit_failed(url, "Lỗi hàng đợi tải ảnh đầy đủ.");
            }
            return;
        };
        match map.entry(key.clone()) {
            Entry::Occupied(mut ent) => {
                let waiters = ent.get_mut();
                if !waiters.contains(&clean) {
                    waiters.push(clean);
                }
                if !waiters.contains(&url) {
                    waiters.push(url);
                }
                return;
            }
            Entry::Vacant(ent) => {
                let mut waiters = vec![clean.clone()];
                if url != clean {
                    waiters.push(url.clone());
                }
                ent.insert(waiters);
            }
        }
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        let mut waiter_guard = FullImageWaiterGuard {
            map: deps.full_img_waiters.clone(),
            key,
            armed: true,
            deps: deps.clone(),
        };
        let _permit = deps.img_sem.clone().acquire_owned().await;
        if !deps.is_current_session() {
            let waiters = waiter_guard.take_waiters();
            for w in waiters {
                deps.emit(AppEvent::FullImageFailed {
                    url: w,
                    error: "Phiên làm việc đã thay đổi.".to_string(),
                });
            }
            return;
        }
        let res = load_or_fetch_full_image(&deps.http, &deps.safe_public_http, &clean).await;
        let waiters = waiter_guard.take_waiters();
        match res {
            Ok((width, height, rgba)) => {
                for w in waiters {
                    deps.emit_if_current(AppEvent::FullImageReady {
                        url: w,
                        width,
                        height,
                        rgba: rgba.clone(),
                    });
                }
            }
            Err(error) => {
                for w in waiters {
                    deps.emit_if_current(AppEvent::FullImageFailed {
                        url: w,
                        error: error.clone(),
                    });
                }
            }
        }
    });
}

async fn load_or_fetch_full_image(
    zalo_http: &reqwest::Client,
    safe_public_http: &reqwest::Client,
    url: &str,
) -> Result<(usize, usize, Vec<u8>), String> {
    let (http_url, _, _) = parse_sprite_meta(url);
    let dyn_img = fetch_and_decode_image(zalo_http, safe_public_http, http_url).await?;
    tokio::task::spawn_blocking(move || resize_media_rgba(dyn_img, 2048))
        .await
        .map_err(|e| format!("full img resize join: {e}"))
}

fn read_cached_image_rgba(cache_dir: &Path, key_stem: &str) -> Option<(usize, usize, Vec<u8>)> {
    let png_path = cache_dir.join(format!("{key_stem}.png"));
    if let Ok(png_bytes) = std::fs::read(&png_path) {
        if let Ok(img) = image::load_from_memory_with_format(&png_bytes, ImageFormat::Png) {
            let rgba = img.to_rgba8();
            let w = rgba.width() as usize;
            let h = rgba.height() as usize;
            if w > 0 && h > 0 {
                return Some((w, h, rgba.into_raw()));
            }
        }
    }
    let bin_path = cache_dir.join(format!("{key_stem}.bin"));
    if let Ok(raw_bin) = std::fs::read(&bin_path) {
        if raw_bin.len() >= 8 {
            let w = u32::from_le_bytes([raw_bin[0], raw_bin[1], raw_bin[2], raw_bin[3]]) as usize;
            let h = u32::from_le_bytes([raw_bin[4], raw_bin[5], raw_bin[6], raw_bin[7]]) as usize;
            let expected_len = w
                .checked_mul(h)
                .and_then(|v| v.checked_mul(4))
                .and_then(|v| v.checked_add(8));
            if w > 0 && h > 0 && expected_len == Some(raw_bin.len()) {
                return Some((w, h, raw_bin[8..].to_vec()));
            }
        }
    }
    None
}

fn write_cached_image_png_atomic(
    cache_dir: &Path,
    key_stem: &str,
    w: usize,
    h: usize,
    rgba: &[u8],
) -> Result<PathBuf, String> {
    if w == 0 || h == 0 || w > u32::MAX as usize || h > u32::MAX as usize {
        return Err("invalid image cache dimensions".to_string());
    }
    let expected = w
        .checked_mul(h)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| "image cache size overflow".to_string())?;
    if rgba.len() != expected {
        return Err("rgba length mismatch for cache write".to_string());
    }
    let img = image::RgbaImage::from_raw(w as u32, h as u32, rgba.to_vec())
        .ok_or_else(|| "failed to construct RgbaImage".to_string())?;
    let mut png_bytes = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|e| format!("cache PNG encode err: {e}"))?;

    std::fs::create_dir_all(cache_dir).map_err(|e| format!("create cache dir: {e}"))?;
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_dir.join(format!("{key_stem}.{}_{seq}.tmp", std::process::id()));
    let png_path = cache_dir.join(format!("{key_stem}.png"));

    std::fs::write(&tmp_path, &png_bytes).map_err(|e| format!("write cache tmp: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, &png_path) {
        let _ = std::fs::remove_file(&tmp_path);
        if !png_path.exists() {
            return Err(format!("rename cache png: {e}"));
        }
    }
    Ok(png_path)
}

fn prune_disk_cache_dir(cache_dir: &Path, max_bytes: u64) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(cache_dir) else {
        return (0, 0);
    };
    let mut removed = 0usize;
    let mut total_bytes = 0u64;
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();

    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
            continue;
        }
        let sz = meta.len();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(sz);
        entries.push((path, sz, mtime));
    }

    if total_bytes <= max_bytes {
        return (removed, total_bytes);
    }

    entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    for (path, sz, _) in entries {
        if total_bytes <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(sz);
            removed += 1;
        }
    }

    (removed, total_bytes)
}

async fn load_or_fetch_image(
    zalo_http: &reqwest::Client,
    safe_public_http: &reqwest::Client,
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
    let key_stem = format!("{hash}_{suffix}");

    {
        let dir = cache_dir.clone();
        let stem = key_stem.clone();
        if let Ok(Some(cached)) =
            tokio::task::spawn_blocking(move || read_cached_image_rgba(&dir, &stem)).await
        {
            return Ok(cached);
        }
    }

    let dyn_img = fetch_and_decode_image(zalo_http, safe_public_http, http_url).await?;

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

    let rgba_for_cache = rgba.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = write_cached_image_png_atomic(&cache_dir, &key_stem, w, h, &rgba_for_cache);
    })
    .await;

    Ok((w, h, rgba))
}

async fn start_qr_flow(ctx: &mut WorkerCtx, internal_tx: &mpsc::UnboundedSender<InternalMsg>) {
    ctx.in_offline_retry = false;
    ctx.cancel_qr();
    ctx.rebuild_zalo_http();
    ctx.emit(AppEvent::AuthPhaseChanged(AuthPhase::RequestingQr));
    let api_type = ctx.login_mode.api_type();
    ctx.log(format!(
        "[QR] Requesting https://wpa.chat.zalo.me/api/login/reqqr (mode={}, zpw_type={api_type}) ...",
        ctx.login_mode.id()
    ));

    let qr = match request_qr(&ctx.http, &ctx.imei, api_type).await {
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

async fn request_qr(
    http: &reqwest::Client,
    imei: &str,
    api_type: u32,
) -> Result<QrData, String> {
    let enc = ParamsEncryptor::new_with_type(api_type, imei, now_ms())?;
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
        return Err(format!("reqqr HTTP {status}"));
    }

    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("Invalid reqqr JSON ({e})"))?;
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
                .map_err(|e| format!("Decrypted reqqr JSON parse err ({e})"))?
        }
        Some(other) if other.is_object() => other.clone(),
        _ => return Err("Missing data in reqqr response".to_string()),
    };

    let qr_obj = data_val.get("data").unwrap_or(&data_val);
    Ok(parse_qr_data(qr_obj))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginError {
    AuthRejected(i64, String),
    Transient(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthRejected(code, msg) => {
                write!(f, "Phiên đăng nhập không hợp lệ (mã {code}: {msg})")
            }
            Self::Transient(msg) => write!(f, "{msg}"),
        }
    }
}

fn classify_login_error_code(error_code: i64, error_message: &str) -> LoginError {
    let msg_clean = error_message.trim();
    let msg_low = msg_clean.to_ascii_lowercase();
    let is_transient_code = matches!(
        error_code,
        408 | 429 | 500..=599 | -10 | -500 | -502 | -503 | -504
    ) || msg_low.contains("timeout")
        || msg_low.contains("temporarily")
        || msg_low.contains("try again")
        || msg_low.contains("maintenance")
        || msg_low.contains("too many requests")
        || msg_low.contains("rate limit");

    if is_transient_code {
        let label = if msg_clean.is_empty() {
            format!("Máy chủ Zalo tạm thời bận (mã {error_code})")
        } else {
            format!("Lỗi tạm thời máy chủ (mã {error_code}: {msg_clean})")
        };
        LoginError::Transient(label)
    } else {
        let label = if msg_clean.is_empty() {
            "Session invalid".to_string()
        } else {
            msg_clean.to_string()
        };
        LoginError::AuthRejected(error_code, label)
    }
}

async fn fetch_login_info(
    http: &reqwest::Client,
    imei: &str,
    zpw_sek: &str,
    api_type: u32,
) -> Result<SessionInfo, LoginError> {
    let enc = ParamsEncryptor::new_with_type(api_type, imei, now_ms()).map_err(LoginError::Transient)?;
    let payload = json!({
        "imei": imei,
        "computer_name": computer_name(),
        "language": "vi",
        "ts": now_ms()
    });
    let params = enc
        .build_signed_params("getlogininfo", &payload.to_string())
        .map_err(LoginError::Transient)?;
    let url = format!("{AUTH_DOMAIN}/api/login/getLoginInfo");

    let resp = http
        .get(&url)
        .header(reqwest::header::COOKIE, format!("zpw_sek={zpw_sek}"))
        .query(&params)
        .send()
        .await
        .map_err(|e| LoginError::Transient(format!("Không thể kết nối máy chủ Zalo: {e}")))?;
    let status = resp.status();
    let body = resp
        .text()
        .await
        .map_err(|e| LoginError::Transient(format!("Lỗi đọc phản hồi getLoginInfo: {e}")))?;
    if !status.is_success() {
        return Err(LoginError::Transient(format!("getLoginInfo HTTP {status}")));
    }

    let root: Value = serde_json::from_str(&body)
        .map_err(|e| LoginError::Transient(format!("getLoginInfo JSON không hợp lệ: {e}")))?;
    let Some(ec) = root.get("error_code").and_then(val_to_i64) else {
        return Err(LoginError::Transient(
            "getLoginInfo thiếu error_code".to_string(),
        ));
    };
    if ec != 0 {
        let msg = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Session invalid");
        return Err(classify_login_error_code(ec, msg));
    }

    let data_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = enc
                .decrypt_resp(s)
                .map_err(|e| LoginError::Transient(format!("Giải mã getLoginInfo lỗi: {e}")))?;
            serde_json::from_str::<Value>(&dec).map_err(|e| {
                LoginError::Transient(format!("Phân tích JSON getLoginInfo sau giải mã lỗi: {e}"))
            })?
        }
        Some(other) if other.is_object() => other.clone(),
        _ => {
            return Err(LoginError::Transient(
                "Phản hồi getLoginInfo thiếu trường data".to_string(),
            ))
        }
    };

    if let Some(iec) = data_val.get("error_code").and_then(val_to_i64) {
        if iec != 0 {
            let msg = data_val
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Session invalid");
            return Err(classify_login_error_code(iec, msg));
        }
    }

    let info = data_val.get("data").unwrap_or(&data_val);
    let zpw_enk = info
        .get("zpw_enk")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if zpw_enk.is_empty() {
        return Err(LoginError::Transient(
            "Phản hồi getLoginInfo thiếu zpw_enk".to_string(),
        ));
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

    let (mut sharefile_restricted_exts, mut sharefile_chunk_size, mut sharefile_max_bytes) =
        parse_sharefile_session_config(info);

    if let Some((srv_exts, srv_chunk, srv_max, srv_map)) =
        fetch_server_sharefile_config(http, imei, api_type).await
    {
        for ext in srv_exts {
            if !sharefile_restricted_exts
                .iter()
                .any(|existing| existing == &ext)
            {
                sharefile_restricted_exts.push(ext);
            }
        }
        if srv_chunk > 0 {
            sharefile_chunk_size = srv_chunk;
        }
        if srv_max > 0 {
            sharefile_max_bytes = srv_max;
        }
        for (k, urls) in srv_map {
            if !urls.is_empty() && service_map.get(&k).is_none_or(|v| v.is_empty()) {
                service_map.insert(k, urls);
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
        api_type,
        sharefile_restricted_exts,
        sharefile_chunk_size,
        sharefile_max_bytes,
    })
}

fn parse_sharefile_session_config(info: &Value) -> (Vec<String>, usize, u64) {
    let settings = info.get("setttings").or_else(|| info.get("settings"));
    let sharefile = settings
        .and_then(|s| s.get("features"))
        .and_then(|f| f.get("sharefile"))
        .or_else(|| settings.and_then(|s| s.get("sharefile")))
        .or_else(|| info.get("features").and_then(|f| f.get("sharefile")))
        .or_else(|| info.get("sharefile"));

    let Some(sf) = sharefile else {
        return (Vec::new(), 0, 0);
    };

    let mut restricted_exts = Vec::new();
    if let Some(arr) = sf.get("restricted_ext_file").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(raw) = item.as_str() {
                let norm = raw.trim().trim_start_matches('.').to_ascii_lowercase();
                if !norm.is_empty() && !restricted_exts.iter().any(|existing| existing == &norm) {
                    restricted_exts.push(norm);
                }
            }
        }
    }

    let chunk_size = sf
        .get("chunk_size_file")
        .and_then(val_to_i64)
        .filter(|&v| (64_000..=10 * 1024 * 1024).contains(&v))
        .map(|v| v as usize)
        .unwrap_or(0);

    let max_bytes = sf
        .get("max_size_share_file_v3")
        .and_then(val_to_i64)
        .filter(|&mb| (1..=1024).contains(&mb))
        .map(|mb| (mb as u64) * 1024 * 1024)
        .unwrap_or(0);

    (restricted_exts, chunk_size, max_bytes)
}

fn build_get_server_info_query(
    imei: &str,
    api_type: u32,
) -> std::collections::BTreeMap<String, String> {
    let mut params = std::collections::BTreeMap::new();
    params.insert("imei".to_string(), imei.to_string());
    params.insert("type".to_string(), api_type.to_string());
    params.insert("client_version".to_string(), API_VERSION.to_string());
    params.insert("computer_name".to_string(), "Web".to_string());
    let signkey = get_sign_key("getserverinfo", &params);
    params.insert("signkey".to_string(), signkey);
    params
}

async fn fetch_server_sharefile_config(
    http: &reqwest::Client,
    imei: &str,
    api_type: u32,
) -> Option<(Vec<String>, usize, u64, HashMap<String, Vec<String>>)> {
    let params = build_get_server_info_query(imei, api_type);
    let url = format!("{AUTH_DOMAIN}/api/login/getServerInfo");
    let resp = http
        .get(&url)
        .query(&params)
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().await.ok()?;
    let root: Value = serde_json::from_str(&body).ok()?;
    if root.get("error_code").and_then(val_to_i64) != Some(0) {
        return None;
    }
    let data = root.get("data")?;
    let (exts, chunk_size, max_bytes) = parse_sharefile_session_config(data);
    let mut srv_map = HashMap::new();
    if let Some(obj) = data.get("zpw_service_map_v3").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(arr) = v.as_array() {
                let urls: Vec<String> = arr
                    .iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect();
                if !urls.is_empty() {
                    srv_map.insert(k.clone(), urls);
                }
            }
        }
    }
    Some((exts, chunk_size, max_bytes, srv_map))
}

async fn activate_session(
    ctx: &mut WorkerCtx,
    session: SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    ctx.in_offline_retry = false;
    ctx.cancel_qr();
    ctx.cancel_ws();

    let account_switched = {
        let prev_canon = ctx
            .storage
            .lock()
            .ok()
            .and_then(|st| st.get_kv("uid"))
            .filter(|s| !s.is_empty())
            .map(|u| canonical_conv_id(&u, false));
        let next_canon = canonical_conv_id(&session.uid, false);
        prev_canon
            .as_deref()
            .is_some_and(|p| !p.is_empty() && !next_canon.is_empty() && p != next_canon)
    };

    if account_switched {
        ctx.log(format!(
            "[AUTH] Account switched -> {}, clearing previous account caches & DB",
            canonical_conv_id(&session.uid, false)
        ));
        if let Ok(mut active) = ctx.active_conv_id.lock() {
            *active = None;
        }
        ctx.clear_account_caches_and_media(false).await;
    }

    if let Ok(mut st) = ctx.storage.lock() {
        if account_switched {
            let _ = st.clear_account_data();
        }
        let _ = st.set_kv("zpw_sek", &session.zpw_sek);
        let _ = st.set_kv("uid", &canonical_conv_id(&session.uid, false));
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
    ctx.update_call_bridge_init();
    ctx.emit(AppEvent::CallStatusChanged {
        available: ctx.call_bridge.is_available(),
        in_call: ctx.call_bridge.in_call(),
        summary: String::new(),
    });

    let (ws_cancel_tx, ws_cancel_rx) = oneshot::channel();
    ctx.ws_cancel = Some(ws_cancel_tx);
    let (ws_repull_tx, ws_repull_rx) = mpsc::unbounded_channel();
    ctx.ws_repull_tx = Some(ws_repull_tx);

    let ws_session = session.clone();
    let ws_storage = ctx.storage.clone();
    let ws_event_tx = ctx.event_tx.clone();
    let ws_repaint = ctx.repaint.clone();
    let ws_itx = internal_tx.clone();
    let ws_async_files = ctx.async_files.clone();
    let ws_epoch = ctx.session_epoch.clone();
    let ws_captured_epoch = ctx.current_epoch();
    let ws_pin_locked = Arc::clone(&ctx.pin_locked);

    tokio::spawn(async move {
        run_ws_loop(
            ws_session,
            ws_storage,
            ws_event_tx,
            ws_repaint,
            ws_itx,
            ws_async_files,
            ws_epoch,
            ws_captured_epoch,
            ws_pin_locked,
            ws_cancel_rx,
            ws_repull_rx,
        )
        .await;
    });

    if ctx
        .sync_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let deps = ctx.deps();
        let itx = internal_tx.clone();
        let guard_flag = ctx.sync_in_flight.clone();
        tokio::spawn(async move {
            let _guard = AtomicFlagGuard(guard_flag);
            sync_all_data(&deps, &session, &itx, false).await;
        });
    }
}

async fn sync_all_data(
    deps: &WorkerDeps,
    session: &SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    full_mode: bool,
) {
    if !deps.is_current_session() {
        return;
    }
    deps.emit_if_current(AppEvent::SyncStatusChanged(if full_mode {
        "Đang đồng bộ sâu toàn bộ dữ liệu...".to_string()
    } else {
        "Đang đồng bộ hồ sơ & hội thoại...".to_string()
    }));

    let mut profile_batch: Vec<(String, String, String)> = Vec::new();

    // 1. Self profile (/api/social/profile/me-v2)
    match fetch_self_profile(&deps.http, session).await {
        Ok((name, avatar_url)) => {
            if !deps.is_current_session() {
                return;
            }
            deps.log(format!(
                "[SYNC] Self profile loaded: name='{name}', has_avt={}",
                !avatar_url.is_empty()
            ));
            if !name.is_empty() || !avatar_url.is_empty() {
                profile_batch.push((session.uid.clone(), name.clone(), avatar_url.clone()));
            }
            if let Ok(st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                if !name.is_empty() {
                    let _ = st.set_kv("display_name", &name);
                }
                if !avatar_url.is_empty() {
                    let _ = st.set_kv("self_avatar_url", &avatar_url);
                }
            }
            let _ = internal_tx.send(InternalMsg::SelfProfileSynced {
                display_name: name.clone(),
                avatar_url: avatar_url.clone(),
                epoch: deps.captured_epoch,
            });
            deps.emit_if_current(AppEvent::SelfProfileUpdated {
                display_name: name,
                avatar_url: avatar_url.clone(),
            });
            if !avatar_url.is_empty() {
                spawn_image_fetch(deps, avatar_url, true);
            }
        }
        Err(e) => deps.log(format!("[SYNC] Self profile error: {e}")),
    }

    if !deps.is_current_session() {
        return;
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

    match fetch_friends(&deps.http, session).await {
        Ok(friends) => {
            deps.log(format!("[SYNC] Loaded {} friends", friends.len()));
            for f in &friends {
                profile_batch.push((f.peer_id.clone(), f.name.clone(), f.avatar_url.clone()));
            }
            all_convs.extend(friends);
        }
        Err(e) => deps.log(format!("[SYNC] Friends fetch error: {e}")),
    }

    let mut group_peer_ids: Vec<String> = Vec::new();
    match fetch_groups(&deps.http, session).await {
        Ok(groups) => {
            deps.log(format!("[SYNC] Loaded {} groups", groups.len()));
            for g in &groups {
                group_peer_ids.push(g.peer_id.clone());
            }
            all_convs.extend(groups);
        }
        Err(e) => deps.log(format!("[SYNC] Groups fetch error: {e}")),
    }

    if !deps.is_current_session() {
        return;
    }
    if let Ok(mut st) = deps.storage.lock() {
        if !deps.is_current_session() {
            return;
        }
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
        let (rtx, mut rrx) =
            mpsc::unbounded_channel::<(String, String, String, Vec<(String, String, String)>)>();
        for gid in group_peer_ids.iter().take(60) {
            let sem = sem.clone();
            let http = deps.http.clone();
            let sess = session.clone();
            let gid = gid.clone();
            let rtx = rtx.clone();
            let epoch = deps.session_epoch.clone();
            let cap_epoch = deps.captured_epoch;
            tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                if epoch.load(Ordering::Acquire) != cap_epoch {
                    return;
                }
                if let Ok((gname, gavatar, mems)) =
                    fetch_group_detail_and_members(&http, &sess, &gid).await
                {
                    let _ = rtx.send((gid, gname, gavatar, mems));
                }
            });
        }
        drop(rtx);

        let mut member_profiles: Vec<(String, String, String)> = Vec::new();
        while let Some((gid, gname, gavatar, mems)) = rrx.recv().await {
            if !deps.is_current_session() {
                return;
            }
            if !gname.is_empty() || !gavatar.is_empty() {
                if let Ok(st) = deps.storage.lock() {
                    if !deps.is_current_session() {
                        return;
                    }
                    let _ = st.update_conversation_profile(
                        &format!("g{gid}"),
                        &gid,
                        true,
                        &gname,
                        &gavatar,
                    );
                }
            }
            member_profiles.extend(mems);
        }
        if !member_profiles.is_empty() && deps.is_current_session() {
            deps.log(format!(
                "[SYNC] Cached {} group member profiles",
                member_profiles.len()
            ));
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.upsert_user_profiles(&member_profiles);
                }
            }
        }
    }

    if !deps.is_current_session() {
        return;
    }

    // 4. Pinned conversations (/api/pinconvers/list)
    match fetch_pinned_conversations(&deps.http, session).await {
        Ok(pinned) => {
            if !deps.is_current_session() {
                return;
            }
            deps.log(format!("[SYNC] Pinned conversations: {}", pinned.len()));
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.set_pinned_conversations(&pinned);
                }
            }
        }
        Err(e) => deps.log(format!("[SYNC] Pinned list error (preserving local): {e}")),
    }

    // 5. Manual unread marks (/api/conv/getUnreadMark)
    match fetch_unread_marks(&deps.http, session).await {
        Ok(unreads) => {
            if !deps.is_current_session() {
                return;
            }
            deps.log(format!("[SYNC] Unread marks: {}", unreads.len()));
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    st.set_manual_unread_marks(&unreads);
                }
            }
        }
        Err(e) => deps.log(format!("[SYNC] Unread marks error (preserving local): {e}")),
    }

    // 6. Archived chat list (/api/archivedchat/list) — log only; never spawn unnamed dead stubs
    match fetch_archived_chats(&deps.http, session).await {
        Ok(archived) => {
            if !archived.is_empty() {
                deps.log(format!(
                    "[SYNC] Archived conversations reported: {}",
                    archived.len()
                ));
            }
        }
        Err(e) => deps.log(format!("[SYNC] Archived list error: {e}")),
    }

    if !deps.is_current_session() {
        return;
    }

    let mut touched_convs: HashSet<String> = HashSet::new();

    // 7. My Cloud history (send2me_id)
    if !session.send2me_id.is_empty() {
        match fetch_cloud_history(
            &deps.http,
            session,
            &session.send2me_id,
            &session.send2me_id,
            false,
            true,
            None,
        )
        .await
        {
            Ok(cloud_msgs) if !cloud_msgs.is_empty() => {
                if !deps.is_current_session() {
                    return;
                }
                deps.log(format!(
                    "[SYNC] Cloud của tôi loaded {} msgs",
                    cloud_msgs.len()
                ));
                touched_convs.insert(session.send2me_id.clone());
                if let Ok(mut st) = deps.storage.lock() {
                    if deps.is_current_session() {
                        let _ = st.insert_messages_batch(&cloud_msgs);
                    }
                }
            }
            Ok(_) => {}
            Err(e) => deps.log(format!("[SYNC] Cloud của tôi error: {e}")),
        }
    }

    let (convs_for_preload, local_latest) = deps
        .storage
        .lock()
        .ok()
        .map(|st| {
            (
                st.load_conversations()
                    .unwrap_or_else(|_| all_convs.clone()),
                st.get_latest_msg_ids_by_conv(),
            )
        })
        .unwrap_or_else(|| (all_convs.clone(), HashMap::new()));

    // 8. Preload last messages across conversations (/api/preloadconvers/get-last-msgs)
    let use_empty_preload = full_mode || local_latest.is_empty();
    let mut unknown_uids = Vec::new();
    let mut unknown_gids = Vec::new();
    match fetch_last_messages_preview(
        &deps.http,
        session,
        &convs_for_preload,
        &local_latest,
        use_empty_preload,
        &deps.event_tx,
        &deps.repaint,
    )
    .await
    {
        Ok((mut preloaded, sticker_refs, clear_unreads)) => {
            if !deps.is_current_session() {
                return;
            }
            deps.log(format!(
                "[SYNC] Preloaded {} recent messages + {} clearUnreads",
                preloaded.len(),
                clear_unreads.len()
            ));
            if let Ok(mut st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                for (cid, _pid, _is_grp, last_mid) in clear_unreads {
                    st.update_last_seen_msg_id(&cid, &last_mid);
                }
                for m in &mut preloaded {
                    if !m.is_self && m.sender_name.is_empty() && !m.sender_id.is_empty() {
                        if let Some(name) = st.get_user_name(&m.sender_id) {
                            m.sender_name = name;
                        }
                    }
                }
                let _ = st.insert_messages_batch(&preloaded);
                for m in &preloaded {
                    let is_group = m.conv_id.starts_with('g');
                    let peer_id = m.conv_id.trim_start_matches('g').to_string();
                    if is_group {
                        if let Some(existing) = st.get_conversation(&m.conv_id) {
                            if existing.name.is_empty()
                                || existing.name == existing.peer_id
                                || existing.name == existing.id
                            {
                                unknown_gids.push(existing.peer_id);
                            }
                        } else {
                            st.ensure_conversation_stub(&m.conv_id, &peer_id, true);
                            unknown_gids.push(peer_id);
                        }
                    } else if let Some(existing) = st.get_conversation(&m.conv_id) {
                        if existing.name.is_empty()
                            || existing.name == existing.peer_id
                            || existing.name == existing.id
                        {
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
        Err(e) => deps.log(format!("[SYNC] Preload last-msgs error: {e}")),
    }

    if !deps.is_current_session() {
        return;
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
    match fetch_last_seen(&deps.http, session, &seen_groups, &seen_oneone).await {
        Ok(seen_entries) => {
            if !deps.is_current_session() {
                return;
            }
            if !seen_entries.is_empty() {
                deps.log(format!(
                    "[SYNC] Cross-device last-seen entries: {}",
                    seen_entries.len()
                ));
                if let Ok(st) = deps.storage.lock() {
                    if deps.is_current_session() {
                        for (cid, _pid, _is_grp, last_mid) in seen_entries {
                            st.update_last_seen_msg_id(&cid, &last_mid);
                        }
                    }
                }
            }
        }
        Err(e) => deps.log(format!("[SYNC] get-last-seen error: {e}")),
    }

    if !deps.is_current_session() {
        return;
    }

    // 10. Group Cloud + Media Store history sync (/api/cm/getrecentv2 + /api/mediastore/preview & list) across ALL active groups
    if !group_peer_ids.is_empty() {
        let sem = Arc::new(Semaphore::new(4));
        let (gtx, mut grx) = mpsc::unbounded_channel::<(String, Vec<ChatMessage>)>();
        for gid in &group_peer_ids {
            let sem = sem.clone();
            let http = deps.http.clone();
            let sess = session.clone();
            let gid = gid.clone();
            let gtx = gtx.clone();
            let epoch = deps.session_epoch.clone();
            let cap_epoch = deps.captured_epoch;
            tokio::spawn(async move {
                let _permit = sem.acquire_owned().await;
                if epoch.load(Ordering::Acquire) != cap_epoch {
                    return;
                }
                let conv_id = format!("g{gid}");
                let mut group_msgs = Vec::new();
                if let Ok(cloud) =
                    fetch_cloud_history(&http, &sess, &conv_id, &gid, true, false, None).await
                {
                    group_msgs.extend(cloud);
                }
                if let Ok(ms) = fetch_group_mediastore_preview(&http, &sess, &conv_id, &gid).await {
                    group_msgs.extend(ms);
                }
                if full_mode {
                    if let Ok(all_ms) =
                        fetch_group_mediastore_list_all(&http, &sess, &conv_id, &gid, 2).await
                    {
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
            if !deps.is_current_session() {
                return;
            }
            deps.log(format!(
                "[SYNC] Group {conv_id} synced {} historical/media items",
                group_msgs.len()
            ));
            touched_convs.insert(conv_id);
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.insert_messages_batch(&group_msgs);
                }
            }
        }
    }

    if !deps.is_current_session() {
        return;
    }

    // 11. Final reconciliation: backfill sender names, conversation timestamps, unread badges,
    // and queue bounded startup backfill for remaining unnamed convs/senders.
    if let Ok(mut st) = deps.storage.lock() {
        if !deps.is_current_session() {
            return;
        }
        let backfilled = st.backfill_missing_sender_names();
        if backfilled > 0 {
            deps.log(format!("[SYNC] Backfilled {backfilled} missing sender names"));
        }
        st.reconcile_conversation_timestamps();
        st.reconcile_unread_counts();
        let pruned = st.prune_ghost_conversations();
        if pruned > 0 {
            deps.log(format!(
                "[SYNC] Pruned {pruned} unnamed empty ghost conversations"
            ));
        }

        let active_cid = deps.active_conv_id.lock().ok().and_then(|g| g.clone());
        if let Some(cid) = active_cid {
            if touched_convs.contains(&cid) {
                if let Ok(msgs) = st.load_messages(&cid, 500) {
                    deps.emit_if_current(AppEvent::MessagesLoaded {
                        conv_id: cid,
                        messages: msgs,
                    });
                }
            }
        }
        st.shrink_memory();
        if let Ok(merged) = st.load_conversations() {
            let mut missing_groups = Vec::new();
            let mut missing_uids = Vec::new();
            for c in &merged {
                let unnamed = c.name.is_empty() || c.name == c.peer_id || c.name == c.id;
                if unnamed {
                    if c.is_group {
                        if missing_groups.len() < 40 {
                            missing_groups.push(c.peer_id.clone());
                        }
                    } else if c.peer_id != session.send2me_id && missing_uids.len() < 100 {
                        missing_uids.push(c.peer_id.clone());
                    }
                }
            }
            // Also sample recent messages in top conversations to backfill missing sender_names.
            for c in merged.iter().take(15) {
                if missing_uids.len() >= 100 {
                    break;
                }
                if let Ok(msgs) = st.load_messages(&c.id, 30) {
                    for m in msgs {
                        if !m.is_self
                            && m.sender_name.is_empty()
                            && !m.sender_id.is_empty()
                            && m.sender_id != "0"
                        {
                            missing_uids.push(m.sender_id);
                            if missing_uids.len() >= 100 {
                                break;
                            }
                        }
                    }
                }
            }
            unknown_gids.extend(missing_groups);
            unknown_uids.extend(missing_uids);

            for c in merged.iter().take(25) {
                if !c.avatar_url.is_empty() {
                    spawn_image_fetch(deps, c.avatar_url.clone(), true);
                }
            }
            let total_msgs = st.total_message_count();
            deps.log(format!(
                "[SYNC] Reconciliation complete: {} convs, {} total cached messages",
                merged.len(),
                total_msgs
            ));
            deps.emit_if_current(AppEvent::ConversationsLoaded(merged));
        }
    }

    if !unknown_uids.is_empty() {
        unknown_uids.sort();
        unknown_uids.dedup();
        unknown_uids.truncate(100);
        let _ = internal_tx.send(InternalMsg::UnknownUidsDiscovered(unknown_uids));
    }
    if !unknown_gids.is_empty() {
        unknown_gids.sort();
        unknown_gids.dedup();
        unknown_gids.truncate(50);
        let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(unknown_gids));
    }

    deps.emit_if_current(AppEvent::SyncStatusChanged(
        "Đã đồng bộ đầy đủ".to_string(),
    ));
}

async fn refresh_pins_and_unreads(deps: &WorkerDeps, session: &SessionInfo) {
    if !deps.is_current_session() {
        return;
    }
    if let Ok(pinned) = fetch_pinned_conversations(&deps.http, session).await {
        if deps.is_current_session() {
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.set_pinned_conversations(&pinned);
                }
            }
        }
    }
    if let Ok(unreads) = fetch_unread_marks(&deps.http, session).await {
        if deps.is_current_session() {
            if let Ok(mut st) = deps.storage.lock() {
                if deps.is_current_session() {
                    st.set_manual_unread_marks(&unreads);
                }
            }
        }
    }
    if !deps.is_current_session() {
        return;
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
        if deps.is_current_session() {
            if let Ok(mut st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                for (cid, _pid, _is_grp, last_mid) in entries {
                    st.update_last_seen_msg_id(&cid, &last_mid);
                }
                st.reconcile_unread_counts();
                if let Ok(convs) = st.load_conversations() {
                    deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_load_older_history(
    deps: WorkerDeps,
    session: SessionInfo,
    ws_repull: Option<mpsc::UnboundedSender<WsControlCmd>>,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    is_send2me: bool,
    oldest_msg_id: String,
) {
    if !deps.is_current_session() {
        return;
    }
    let before = deps
        .storage
        .lock()
        .ok()
        .map(|st| st.count_messages_for_conv(&conv_id))
        .unwrap_or(0);

    let db_oldest = deps
        .storage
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
            fetch_cloud_history(&deps.http, &session, &conv_id, &peer_id, true, false, cursor),
            fetch_group_mediastore_preview(&deps.http, &session, &conv_id, &peer_id),
            fetch_group_mediastore_list_all(&deps.http, &session, &conv_id, &peer_id, 3)
        );
        if !deps.is_current_session() {
            return;
        }
        let mut first_err: Option<String> = None;
        let mut any_ok = false;
        for res in [c_res, p_res, l_res] {
            match res {
                Ok(v) => {
                    any_ok = true;
                    collected.extend(v);
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if !any_ok {
            let err = first_err.unwrap_or_else(|| "Lỗi mạng không xác định".to_string());
            deps.log(format!("[SYNC] LoadOlderHistory {conv_id} failed: {err}"));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Không tải được lịch sử cũ: {err}"),
                is_error: true,
            });
            deps.emit_if_current(AppEvent::HistoryLoadDone {
                conv_id,
                added: 0,
                note: format!("Không tải được lịch sử cũ ({err})"),
            });
            return;
        }
        if let Ok(mut st) = deps.storage.lock() {
            if !deps.is_current_session() {
                return;
            }
            let _ = st.insert_messages_batch(&collected);
            st.backfill_missing_sender_names();
            st.reconcile_conversation_by_id(&conv_id);
            st.reconcile_unread_counts();
            if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                deps.emit_if_current(AppEvent::MessagesLoaded {
                    conv_id: conv_id.clone(),
                    messages: merged,
                });
            }
            if let Ok(convs) = st.load_conversations() {
                deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
            }
        }
        let after = deps
            .storage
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
        deps.log(format!("[SYNC] LoadOlderHistory {conv_id}: +{added}"));
        deps.emit_if_current(AppEvent::HistoryLoadDone { conv_id, added, note });
    } else if is_send2me {
        match fetch_cloud_history(&deps.http, &session, &conv_id, &peer_id, false, true, cursor).await {
            Ok(cloud) => {
                if !deps.is_current_session() {
                    return;
                }
                if let Ok(mut st) = deps.storage.lock() {
                    if !deps.is_current_session() {
                        return;
                    }
                    let _ = st.insert_messages_batch(&cloud);
                    st.reconcile_conversation_by_id(&conv_id);
                    if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                        deps.emit_if_current(AppEvent::MessagesLoaded {
                            conv_id: conv_id.clone(),
                            messages: merged,
                        });
                    }
                }
                let after = deps
                    .storage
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
                deps.emit_if_current(AppEvent::HistoryLoadDone { conv_id, added, note });
            }
            Err(e) => {
                deps.log(format!("[SYNC] LoadOlderHistory Cloud failed: {e}"));
                deps.emit_if_current(AppEvent::ToastNotice {
                    message: format!("Không tải được lịch sử Cloud: {e}"),
                    is_error: true,
                });
                deps.emit_if_current(AppEvent::HistoryLoadDone {
                    conv_id,
                    added: 0,
                    note: format!("Không tải được lịch sử Cloud ({e})"),
                });
            }
        }
    } else {
        match fetch_last_messages_preview(
            &deps.http,
            &session,
            &[],
            &HashMap::new(),
            true,
            &deps.event_tx,
            &deps.repaint,
        )
        .await
        {
            Ok((mut preloaded, _, clear_unreads)) => {
                if !deps.is_current_session() {
                    return;
                }
                if let Ok(mut st) = deps.storage.lock() {
                    if !deps.is_current_session() {
                        return;
                    }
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
                    let mut touched_convs: BTreeSet<String> = BTreeSet::new();
                    touched_convs.insert(conv_id.clone());
                    for m in &preloaded {
                        if !m.conv_id.is_empty() {
                            touched_convs.insert(m.conv_id.clone());
                        }
                    }
                    let _ = st.insert_messages_batch(&preloaded);
                    st.backfill_missing_sender_names();
                    for cid in &touched_convs {
                        st.reconcile_conversation_by_id(cid);
                    }
                    st.reconcile_unread_counts();
                    if let Ok(merged) = st.load_messages(&conv_id, 1000) {
                        deps.emit_if_current(AppEvent::MessagesLoaded {
                            conv_id: conv_id.clone(),
                            messages: merged,
                        });
                    }
                    if let Ok(convs) = st.load_conversations() {
                        deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
                    }
                }
                if let Some(tx) = ws_repull {
                    let _ = tx.send(WsControlCmd::Repull);
                }
                let after = deps
                    .storage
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
                deps.emit_if_current(AppEvent::HistoryLoadDone { conv_id, added, note });
            }
            Err(e) => {
                deps.log(format!("[SYNC] LoadOlderHistory 1-1 failed: {e}"));
                deps.emit_if_current(AppEvent::ToastNotice {
                    message: format!("Không tải được tin nhắn 1-1 từ máy chủ: {e}"),
                    is_error: true,
                });
                deps.emit_if_current(AppEvent::HistoryLoadDone {
                    conv_id,
                    added: 0,
                    note: format!("Không đồng bộ được lịch sử ({e})"),
                });
            }
        }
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
            ("zpw_type", session.api_type().to_string()),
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
            ("zpw_type", session.api_type().to_string()),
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
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("pinconvers error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("pinconvers decrypt JSON err: {e}"))?
        }
        Some(other) if !other.is_null() => other.clone(),
        _ => return Err("pinconvers missing data".to_string()),
    };
    check_inner_error_code(&dec_val)?;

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
            ("zpw_type", session.api_type().to_string()),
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
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("getUnreadMark error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("getUnreadMark decrypt JSON err: {e}"))?
        }
        Some(other) if !other.is_null() => other.clone(),
        _ => return Err("getUnreadMark missing data".to_string()),
    };
    check_inner_error_code(&dec_val)?;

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
            ("zpw_type", session.api_type().to_string()),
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
            ("zpw_type", session.api_type().to_string()),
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
            ("zpw_type", session.api_type().to_string()),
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
        .map_err(|e| format!("get-last-msgs JSON err ({e})"))?;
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
            ("zpw_type", session.api_type().to_string()),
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
        let src_url = if item_type == "file" {
            first_valid_url(
                item,
                &["hd_url", "src_url", "file_url", "fileUrl", "url", "href"],
            )
        } else {
            first_valid_url(item, &["hd_url", "src_url", "url", "href"])
        };
        let is_photo_item =
            item_type == "photo" || item_type == "image" || (item_type == "media" && sub_type != 2);
        let exclude = if is_photo_item { "" } else { src_url.as_str() };
        let thumb_keys: &[&str] = if is_photo_item {
            &["thumb_url", "thumb", "normal_url"]
        } else {
            &["thumb_url", "thumb"]
        };
        let thumb_raw = first_valid_image_url(item, thumb_keys, exclude);
        let thumb_url = if !thumb_raw.is_empty() {
            thumb_raw
        } else if is_photo_item && is_valid_image_url(&src_url, "") {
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
                let params_val = parse_nested_params(item);
                let fname_opt = extract_file_message_name(item, params_val.as_ref());
                let fsize = [Some(item), params_val.as_ref()]
                    .into_iter()
                    .flatten()
                    .find_map(|layer| {
                        layer
                            .get("file_size")
                            .or_else(|| layer.get("fileSize"))
                            .or_else(|| layer.get("total_size"))
                            .or_else(|| layer.get("totalSize"))
                            .or_else(|| layer.get("size"))
                            .and_then(val_to_i64)
                            .filter(|&v| v > 0)
                    })
                    .map(|v| format_file_size(v as u64))
                    .unwrap_or_default();
                let txt = match (fname_opt.as_deref(), fsize.is_empty()) {
                    (Some(fname), false) => format!("[File] {fname} ({fsize})"),
                    (Some(fname), true) => format!("[File] {fname}"),
                    (None, false) => format!("[File đính kèm] ({fsize})"),
                    (None, true) => "[File đính kèm]".to_string(),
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
            ("zpw_type", session.api_type().to_string()),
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
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("mediastore preview error_code={ec}"));
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("mediastore preview decrypt JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => return Ok(Vec::new()),
    };
    check_inner_error_code(&dec_val)?;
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
    let (url, clean_id) = if is_send2me {
        let dom = session.domain_for("media_store_send2me", DEFAULT_MEDIA_STORE_SEND2ME_DOMAIN);
        (format!("{dom}/api/media/oneone/list"), String::new())
    } else {
        let dom = session.domain_for("media_store", DEFAULT_MEDIA_STORE_DOMAIN);
        (
            format!("{dom}/api/mediastore/list"),
            peer_id.trim_start_matches('g').to_string(),
        )
    };
    let mut all = Vec::new();
    let mut any_success = false;
    let mut first_err: Option<String> = None;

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
            let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
                Ok(e) => e,
                Err(e) => {
                    first_err.get_or_insert(format!("mediastore {media_type} encrypt err: {e}"));
                    break;
                }
            };
            let resp = match http
                .get(&url)
                .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
                .query(&[
                    ("zpw_ver", API_VERSION.to_string()),
                    ("zpw_type", session.api_type().to_string()),
                    ("params", enc),
                ])
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    first_err.get_or_insert(format!("mediastore {media_type} HTTP err: {e}"));
                    break;
                }
            };
            if !resp.status().is_success() {
                first_err.get_or_insert(format!(
                    "mediastore {media_type} HTTP {}",
                    resp.status()
                ));
                break;
            }
            let body = match resp.text().await {
                Ok(b) => b,
                Err(e) => {
                    first_err.get_or_insert(format!("mediastore {media_type} read err: {e}"));
                    break;
                }
            };
            let root = match serde_json::from_str::<Value>(&body) {
                Ok(v) => v,
                Err(e) => {
                    first_err.get_or_insert(format!("mediastore {media_type} JSON err: {e}"));
                    break;
                }
            };
            let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
            if ec != 0 {
                first_err.get_or_insert(format!("mediastore {media_type} error_code={ec}"));
                break;
            }
            let dec_val = match root.get("data") {
                Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
                    Ok(dec) => match serde_json::from_str::<Value>(&dec) {
                        Ok(v) => v,
                        Err(e) => {
                            first_err.get_or_insert(format!(
                                "mediastore {media_type} decrypt JSON err: {e}"
                            ));
                            break;
                        }
                    },
                    Err(e) => {
                        first_err.get_or_insert(format!("mediastore {media_type} decrypt err: {e}"));
                        break;
                    }
                },
                Some(other) => other.clone(),
                None => Value::Null,
            };
            if let Err(e) = check_inner_error_code(&dec_val) {
                first_err.get_or_insert(format!("mediastore {media_type} {e}"));
                break;
            }
            any_success = true;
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
    if !any_success {
        return Err(first_err.unwrap_or_else(|| "mediastore list failed".to_string()));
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

struct UidResolveGuard {
    tracker: Arc<Mutex<ResolveTracker>>,
    uids: Vec<String>,
}

impl Drop for UidResolveGuard {
    fn drop(&mut self) {
        if let Ok(mut rt) = self.tracker.lock() {
            rt.finish_uids(&self.uids);
        }
    }
}

struct GroupResolveGuard {
    tracker: Arc<Mutex<ResolveTracker>>,
    gid: String,
}

impl Drop for GroupResolveGuard {
    fn drop(&mut self) {
        if let Ok(mut rt) = self.tracker.lock() {
            rt.finish_group(&self.gid);
        }
    }
}

async fn resolve_unknown_profiles(deps: &WorkerDeps, session: &SessionInfo, uids: Vec<String>) {
    if !deps.is_current_session() {
        return;
    }
    let filtered = match deps.resolve_tracker.lock() {
        Ok(mut rt) => rt.filter_and_mark_uids(uids),
        Err(_) => return,
    };
    if filtered.is_empty() {
        return;
    }
    let _guard = UidResolveGuard {
        tracker: deps.resolve_tracker.clone(),
        uids: filtered.clone(),
    };

    let domain = session.domain_for("profile", DEFAULT_PROFILE_DOMAIN);
    let url = format!("{domain}/api/social/friend/getprofiles/v2?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());

    for chunk in filtered.chunks(50) {
        if !deps.is_current_session() {
            return;
        }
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
        if !deps.is_current_session() {
            return;
        }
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
                        if !deps.is_current_session() {
                            return;
                        }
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
                                deps.emit_if_current(AppEvent::ConversationUpdated(updated));
                            }
                        }
                    }
                    if !avatar.is_empty() {
                        spawn_image_fetch(deps, avatar, true);
                    }
                }
            }
        }
        if !profs.is_empty() && deps.is_current_session() {
            if let Ok(mut st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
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
            ("zpw_type", session.api_type().to_string()),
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
    if !deps.is_current_session() {
        return;
    }
    let filtered = match deps.resolve_tracker.lock() {
        Ok(mut rt) => rt.filter_and_mark_groups(gids),
        Err(_) => return,
    };
    if filtered.is_empty() {
        return;
    }

    let sem = Arc::new(Semaphore::new(4));
    let (rtx, mut rrx) =
        mpsc::unbounded_channel::<(String, String, String, Vec<(String, String, String)>)>();

    for gid in filtered {
        let sem = sem.clone();
        let http = deps.http.clone();
        let sess = session.clone();
        let rtx = rtx.clone();
        let tracker = deps.resolve_tracker.clone();
        let epoch = deps.session_epoch.clone();
        let cap_epoch = deps.captured_epoch;
        tokio::spawn(async move {
            let _grp_guard = GroupResolveGuard {
                tracker,
                gid: gid.clone(),
            };
            let _permit = sem.acquire_owned().await;
            if epoch.load(Ordering::Acquire) != cap_epoch {
                return;
            }
            if let Ok((name, avatar, members)) =
                fetch_group_detail_and_members(&http, &sess, &gid).await
            {
                let _ = rtx.send((gid, name, avatar, members));
            }
        });
    }
    drop(rtx);

    while let Some((gid, name, avatar, members)) = rrx.recv().await {
        if !deps.is_current_session() {
            return;
        }
        let conv_id = format!("g{gid}");
        if !name.is_empty() || !avatar.is_empty() {
            deps.log(format!(
                "[SYNC] Resolved group {conv_id} -> '{name}' ({} mems)",
                members.len()
            ));
            if let Ok(st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                let _ = st.update_conversation_profile(&conv_id, &gid, true, &name, &avatar);
                if let Some(updated) = st.get_conversation(&conv_id) {
                    deps.emit_if_current(AppEvent::ConversationUpdated(updated));
                }
            }
            if !avatar.is_empty() {
                spawn_image_fetch(deps, avatar, true);
            }
        }
        if !members.is_empty() && deps.is_current_session() {
            if let Ok(mut st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                let _ = st.upsert_user_profiles(&members);
                if st.backfill_missing_sender_names() > 0 {
                    let is_active = deps
                        .active_conv_id
                        .lock()
                        .ok()
                        .and_then(|g| g.clone())
                        .as_deref()
                        == Some(conv_id.as_str());
                    if is_active {
                        if let Ok(msgs) = st.load_messages(&conv_id, 500) {
                            deps.emit_if_current(AppEvent::MessagesLoaded {
                                conv_id,
                                messages: msgs,
                            });
                        }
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
    deps: WorkerDeps,
    session: SessionInfo,
    stickers: Vec<(String, String, i64)>,
) {
    if !deps.is_current_session() {
        return;
    }
    let domain = session.domain_for("sticker", DEFAULT_STICKER_DOMAIN);
    let url = format!("{domain}/api/message/sticker/sticker_detail");

    let mut seen = HashSet::new();
    for (conv_id, msg_id, sid) in stickers {
        if !deps.is_current_session() {
            return;
        }
        if conv_id.trim().is_empty()
            || msg_id.trim().is_empty()
            || sid <= 0
            || !seen.insert((conv_id.clone(), msg_id.clone(), sid))
        {
            continue;
        }

        let cached_opt = deps.sticker_cache.lock().ok().and_then(|sc| {
            if let Some(item) = sc.get(sid) {
                Some(Some(item))
            } else if sc.is_neg_cached(sid) {
                Some(None)
            } else {
                None
            }
        });
        let item = match cached_opt {
            Some(Some(cached)) => cached,
            Some(None) => continue,
            None => {
        let _permit = deps.sticker_sem.clone().acquire_owned().await;
                if !deps.is_current_session() {
                    return;
                }
                let recheck = deps.sticker_cache.lock().ok().and_then(|sc| {
                    if let Some(item) = sc.get(sid) {
                        Some(Some(item))
                    } else if sc.is_neg_cached(sid) {
                        Some(None)
                    } else {
                        None
                    }
                });
                match recheck {
                    Some(Some(cached)) => cached,
                    Some(None) => continue,
                    None => {
                        let fetched = async {
                            let enc =
                                session_encode_aes(&session.zpw_enk, &json!({ "sid": sid }).to_string())
                                    .ok()?;
                            let resp = deps
                                .http
                                .get(&url)
                                .timeout(Duration::from_secs(15))
                                .header(
                                    reqwest::header::COOKIE,
                                    format!("zpw_sek={}", session.zpw_sek),
                                )
                                .query(&[
                                    ("zpw_ver", API_VERSION.to_string()),
                                    ("zpw_type", session.api_type().to_string()),
                                    ("params", enc),
                                ])
                                .send()
                                .await
                                .ok()?;
                            if !resp.status().is_success() {
                                return None;
                            }
                            let body = resp.text().await.ok()?;
                            let root = serde_json::from_str::<Value>(&body).ok()?;
                            if root.get("error_code").and_then(val_to_i64).unwrap_or(-1) != 0 {
                                return None;
                            }
                            let dec_val = match root.get("data") {
                                Some(Value::String(s)) => {
                                    let dec = session_decode_aes(&session.zpw_enk, s).ok()?;
                                    serde_json::from_str::<Value>(&dec).ok()?
                                }
                                Some(other) => other.clone(),
                                None => return None,
                            };
                            let d = dec_val.get("data").unwrap_or(&dec_val);
                            parse_sticker_item_json(d)
                        }
                        .await;
                        match fetched {
                            Some(parsed) => {
                                if let Ok(mut sc) = deps.sticker_cache.lock() {
                                    sc.insert(parsed.clone());
                                }
                                parsed
                            }
                            None => {
                                if let Ok(mut sc) = deps.sticker_cache.lock() {
                                    sc.mark_failed(sid);
                                }
                                continue;
                            }
                        }
                    }
                }
            }
        };

        if !deps.is_current_session() {
            return;
        }
        let resolved_url = sticker_display_url(&item);
        if let Ok(st) = deps.storage.lock() {
            if !deps.is_current_session() {
                return;
            }
            if let Some(updated) = st.update_message_thumb(&conv_id, &msg_id, &resolved_url) {
                deps.emit_if_current(AppEvent::MessageUpdated(updated));
            }
        }
        spawn_image_fetch(&deps, resolved_url, false);
    }
}

async fn handle_load_sticker_pack(deps: WorkerDeps, session: SessionInfo, cate_id: i64) {
    if !deps.is_current_session() {
        return;
    }
    let fail = |error: String| {
        deps.log(format!("[STICKER] Pack {cate_id} failed: {error}"));
        deps.emit_if_current(AppEvent::StickerPackFailed { cate_id, error });
    };

    let domain = session.domain_for("sticker", DEFAULT_STICKER_DOMAIN);
    let url = format!("{domain}/api/message/sticker/category/sticker_detail");
    let payload = json!({ "cid": cate_id.to_string() });
    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(e) => e,
        Err(e) => {
            fail(format!("Mã hóa yêu cầu sticker lỗi: {e}"));
            return;
        }
    };
    let resp = match deps
        .http
        .get(&url)
        .timeout(Duration::from_secs(15))
        .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
        .query(&[
            ("zpw_ver", API_VERSION.to_string()),
            ("zpw_type", session.api_type().to_string()),
            ("params", enc),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            fail(format!("HTTP err: {e}"));
            return;
        }
    };
    if !resp.status().is_success() {
        fail(format!("HTTP {}", resp.status()));
        return;
    }
    let body = match resp.text().await {
        Ok(b) => b,
        Err(e) => {
            fail(format!("Read err: {e}"));
            return;
        }
    };
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            fail(format!("JSON err: {e}"));
            return;
        }
    };
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        fail(format!("error_code={ec}"));
        return;
    }
    let dec_val = match root.get("data") {
        Some(Value::String(s)) => match session_decode_aes(&session.zpw_enk, s) {
            Ok(dec) => match serde_json::from_str::<Value>(&dec) {
                Ok(v) => v,
                Err(e) => {
                    fail(format!("Decrypt JSON err: {e}"));
                    return;
                }
            },
            Err(e) => {
                fail(format!("Decrypt err: {e}"));
                return;
            }
        },
        Some(other) => other.clone(),
        None => {
            fail("Missing data field".to_string());
            return;
        }
    };
    if let Err(e) = check_inner_error_code(&dec_val) {
        fail(e);
        return;
    }
    if !deps.is_current_session() {
        return;
    }
    let arr_opt = dec_val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| dec_val.as_array());
    let mut items = Vec::new();
    if let Some(arr) = arr_opt {
        let mut sc_guard = deps.sticker_cache.lock().ok();
        for entry in arr {
            if let Some(item) = parse_sticker_item_json(entry) {
                if let Some(sc) = sc_guard.as_mut() {
                    sc.insert(item.clone());
                }
                items.push(item);
            }
        }
    }
    deps.log(format!(
        "[STICKER] Loaded {} stickers for pack {cate_id}",
        items.len()
    ));
    deps.emit_if_current(AppEvent::StickerPackLoaded { cate_id, items });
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
            ("zpw_type", session.api_type().to_string()),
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
    let url = format!("{domain}/api/group/getlg/v4?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());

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
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        return Err(format!("getlg/v4 error_code={ec}"));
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
    let mut any_chunk_ok = false;
    let mut first_chunk_err: Option<String> = None;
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
            format!("{domain}/api/group/getmg-v2?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());

        let resp2 = match http
            .post(&mg_url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(format!("params={enc_q}"))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                first_chunk_err.get_or_insert(format!("getmg-v2 HTTP err: {e}"));
                continue;
            }
        };
        if !resp2.status().is_success() {
            first_chunk_err.get_or_insert(format!("getmg-v2 HTTP {}", resp2.status()));
            continue;
        }
        let body2 = match resp2.text().await {
            Ok(b) => b,
            Err(e) => {
                first_chunk_err.get_or_insert(format!("getmg read err: {e}"));
                continue;
            }
        };
        let root2: Value = match serde_json::from_str(&body2) {
            Ok(v) => v,
            Err(e) => {
                first_chunk_err.get_or_insert(format!("getmg JSON err: {e}"));
                continue;
            }
        };
        let ec2 = root2.get("error_code").and_then(val_to_i64).unwrap_or(-1);
        if ec2 != 0 {
            first_chunk_err.get_or_insert(format!("getmg error_code={ec2}"));
            continue;
        }
        let info_val = match root2.get("data") {
            Some(Value::String(s)) => {
                let dec = match session_decode_aes(&session.zpw_enk, s) {
                    Ok(d) => d,
                    Err(e) => {
                        first_chunk_err.get_or_insert(format!("getmg decrypt err: {e}"));
                        continue;
                    }
                };
                match serde_json::from_str::<Value>(&dec) {
                    Ok(v) => v,
                    Err(e) => {
                        first_chunk_err.get_or_insert(format!("getmg decrypt JSON err: {e}"));
                        continue;
                    }
                }
            }
            Some(other) => other.clone(),
            None => Value::Null,
        };
        any_chunk_ok = true;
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

    if !any_chunk_ok {
        return Err(first_chunk_err.unwrap_or_else(|| "getmg-v2 failed for all chunks".to_string()));
    }

    Ok(convs)
}

fn check_inner_error_code(dec: &Value) -> Result<(), String> {
    let ec_obj = if dec.get("error_code").is_some() {
        Some(dec)
    } else {
        dec.get("data").filter(|d| d.get("error_code").is_some())
    };
    if let Some(obj) = ec_obj {
        if let Some(ec) = obj.get("error_code").and_then(val_to_i64) {
            if ec != 0 {
                let em = obj
                    .get("error_message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("API error");
                return Err(format!("inner error_code={ec}: {em}"));
            }
        }
    }
    Ok(())
}

fn parse_encrypted_api_response(
    zpw_enk: &str,
    body: &str,
    check_inner: bool,
) -> Result<Value, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("Invalid JSON ({e})"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let emsg = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("API error");
        return Err(format!("error_code={ec}: {emsg}"));
    }
    let decoded = match root.get("data") {
        Some(Value::String(s)) if !s.trim().is_empty() => {
            let dec = session_decode_aes(zpw_enk, s)
                .map_err(|e| format!("Response decrypt err: {e}"))?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("Response decrypted JSON err: {e}"))?
        }
        Some(other) => other.clone(),
        None => Value::Null,
    };
    if check_inner {
        check_inner_error_code(&decoded)?;
    }
    Ok(decoded)
}

fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn strip_http_urls_from_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(pos) = rest.find("https://").or_else(|| rest.find("http://")) {
        let https_pos = rest.find("https://");
        let http_pos = rest.find("http://");
        let start = match (https_pos, http_pos) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => pos,
        };
        out.push_str(&rest[..start]);
        out.push_str("<url>");
        let after = &rest[start..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>' | ',' | ';'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn reqwest_error_cause_chain(err: &reqwest::Error) -> String {
    let mut parts = Vec::new();
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    for _ in 0..4 {
        let Some(src) = cur else {
            break;
        };
        let cleaned = strip_http_urls_from_text(&src.to_string());
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() && !parts.iter().any(|existing| existing == trimmed) {
            parts.push(trimmed.to_string());
        }
        cur = src.source();
    }
    if parts.is_empty() {
        let top = strip_http_urls_from_text(&err.to_string());
        let trimmed = top.trim();
        if trimmed.is_empty() {
            "unknown transport error".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        parts.join(" -> ")
    }
}

fn format_user_http_error(action_vi: &str, err: &reqwest::Error) -> String {
    if err.is_timeout() {
        format!("{action_vi} quá thời gian chờ phản hồi từ máy chủ.")
    } else if err.is_connect() {
        format!("{action_vi} thất bại: không thể kết nối máy chủ (vui lòng kiểm tra mạng).")
    } else {
        format!("{action_vi} thất bại: kết nối bị gián đoạn khi gửi dữ liệu.")
    }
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
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        let mut req = http
            .post(url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );
        if attempt > 0 {
            req = req.header(reqwest::header::CONNECTION, "close");
        }
        let resp = match req.body(body_form.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                if attempt == 0 {
                    continue;
                }
                return Err(format_user_http_error("Gửi yêu cầu", &e));
            }
        };
        let status = resp.status();
        let body = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                if attempt == 0 {
                    continue;
                }
                return Err(format_user_http_error("Gửi yêu cầu", &e));
            }
        };
        if !status.is_success() {
            if attempt == 0 && is_retryable_http_status(status) {
                continue;
            }
            return Err(format!("HTTP {status}"));
        }
        return parse_encrypted_api_response(&session.zpw_enk, &body, false);
    }
    Err("Gửi yêu cầu thất bại.".to_string())
}

async fn post_form_encrypted_checked(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    payload: &Value,
) -> Result<Value, String> {
    let dec = post_form_encrypted(http, session, url, payload).await?;
    check_inner_error_code(&dec)?;
    Ok(dec)
}

async fn get_encrypted_raw_decoded(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    payload: &Value,
) -> Result<Value, String> {
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
        let mut req = http
            .get(url)
            .header(reqwest::header::COOKIE, format!("zpw_sek={}", session.zpw_sek))
            .query(&[
                ("zpw_ver", API_VERSION.to_string()),
                ("zpw_type", session.api_type().to_string()),
                ("params", enc.clone()),
            ]);
        if attempt > 0 {
            req = req.header(reqwest::header::CONNECTION, "close");
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                if attempt == 0 {
                    continue;
                }
                return Err(format_user_http_error("Gửi yêu cầu", &e));
            }
        };
        let status = resp.status();
        let body = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                if attempt == 0 {
                    continue;
                }
                return Err(format_user_http_error("Gửi yêu cầu", &e));
            }
        };
        if !status.is_success() {
            if attempt == 0 && is_retryable_http_status(status) {
                continue;
            }
            return Err(format!("HTTP {status}"));
        }
        return parse_encrypted_api_response(&session.zpw_enk, &body, false);
    }
    Err("Gửi yêu cầu thất bại.".to_string())
}

async fn get_encrypted_checked(
    http: &reqwest::Client,
    session: &SessionInfo,
    url: &str,
    payload: &Value,
) -> Result<Value, String> {
    let dec = get_encrypted_raw_decoded(http, session, url, payload).await?;
    check_inner_error_code(&dec)?;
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
) -> Result<(), String> {
    if !crate::map_view::is_valid_lat_lon(lat, lon) {
        let error = "Tọa độ vị trí không hợp lệ.".to_string();
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id,
            error: error.clone(),
        });
        return Err(error);
    }
    let client_id = gen_client_id();
    let href = crate::map_view::google_maps_url(lat, lon);
    let display_label = if label.trim().is_empty() {
        format!("{lat:.5}, {lon:.5}")
    } else {
        label.trim().to_string()
    };
    let title = format!("[Vị trí] {display_label}");
    let desc = format!("Tọa độ: {lat:.6}, {lon:.6}");
    let clean_peer = clean_peer_id(&peer_id, is_group).to_string();
    let (link_url, link_payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/sendlink?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "grid": clean_peer,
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
            format!("{domain}/api/message/link?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "toId": clean_peer,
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
            if !deps.is_current_session() {
                return Ok(());
            }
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
                if deps.is_current_session() {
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
            }
            deps.log(format!("[MAP] Sent location '{display_label}' to {conv_id}"));
            deps.emit_if_current(AppEvent::MessageSent(msg));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Đã gửi vị trí: {display_label}"),
                is_error: false,
            });
            Ok(())
        }
        Err(error) => {
            deps.log(format!("[MAP] Send location failed ({conv_id}): {error}"));
            deps.emit_if_current(AppEvent::SendFailed {
                conv_id,
                error: error.clone(),
            });
            Err(error)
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
) -> Result<(), String> {
    let client_id = gen_client_id();
    let clean_peer = clean_peer_id(&peer_id, is_group).to_string();
    if let Some(href) = crate::win_emoji::extract_first_http_url(&text) {
        let (host, meta_title, meta_desc, meta_thumb) =
            fetch_link_preview_meta(&deps.safe_public_http, &href).await;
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
                format!("{domain}/api/group/sendlink?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
                json!({
                    "grid": clean_peer,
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
                format!("{domain}/api/message/link?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
                json!({
                    "toId": clean_peer,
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

        match post_form_encrypted_checked(&deps.http, &session, &link_url, &link_payload).await {
            Ok(dec) => {
                if !deps.is_current_session() {
                    return Ok(());
                }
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
                    if deps.is_current_session() {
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
                }
                deps.log(format!("[LINK] Sent link to {conv_id} (msg_id={})", msg.msg_id));
                deps.emit_if_current(AppEvent::MessageSent(msg));
                return Ok(());
            }
            Err(e) => {
                deps.log(format!("[LINK] sendlink failed ({e}), falling back to text SMS"));
            }
        }
    }

    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/sendmsg?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "message": text,
                "clientId": client_id,
                "imei": session.imei,
                "grid": clean_peer,
                "visibility": 0
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/sms?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "message": text,
                "clientId": client_id,
                "imei": session.imei,
                "toid": clean_peer
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            if !deps.is_current_session() {
                return Ok(());
            }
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
                if deps.is_current_session() {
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
            }
            deps.log(format!("[MSG] Sent text to {conv_id} (msg_id={})", msg.msg_id));
            deps.emit_if_current(AppEvent::MessageSent(msg));
            Ok(())
        }
        Err(error) => {
            deps.log(format!("[MSG] Send failed: {error}"));
            deps.emit_if_current(AppEvent::SendFailed {
                conv_id,
                error: error.clone(),
            });
            Err(error)
        }
    }
}

const PHOTO_COMPRESS_TARGET_BYTES: usize = 5 * 1024 * 1024;
const PHOTO_MAX_UPLOAD_BYTES: usize = 10 * 1024 * 1024;
const PHOTO_MAX_DIMENSION: u32 = 2560;

fn flatten_to_rgb_white(img: &DynamicImage) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut rgb = image::RgbImage::new(w, h);
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = src.0;
        let alpha = a as u16;
        let inv = 255 - alpha;
        dst.0 = [
            ((r as u16 * alpha + 255 * inv) / 255) as u8,
            ((g as u16 * alpha + 255 * inv) / 255) as u8,
            ((b as u16 * alpha + 255 * inv) / 255) as u8,
        ];
    }
    rgb
}

fn replace_filename_ext_jpg(safe_name: &str) -> String {
    let stem = match safe_name.rfind('.') {
        Some(idx) if idx > 0 => &safe_name[..idx],
        _ => safe_name,
    };
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        "photo.jpg".to_string()
    } else {
        format!("{trimmed}.jpg")
    }
}

fn prepare_photo_upload_payload(
    filename: &str,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<(String, Vec<u8>, u32, u32), String> {
    if bytes.is_empty() {
        return Err("Không thể gửi ảnh rỗng (0 byte).".to_string());
    }
    let safe_name = sanitize_upload_filename(filename);
    let fmt = image::guess_format(&bytes).ok();
    if fmt == Some(ImageFormat::Gif) {
        if bytes.len() <= PHOTO_MAX_UPLOAD_BYTES {
            return Ok((safe_name, bytes, width.max(1), height.max(1)));
        }
        return Err("Ảnh GIF vượt giới hạn 10 MB của Zalo.".to_string());
    }
    if matches!(
        fmt,
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)
    ) && bytes.len() <= PHOTO_COMPRESS_TARGET_BYTES
        && width > 0
        && width <= PHOTO_MAX_DIMENSION
        && height > 0
        && height <= PHOTO_MAX_DIMENSION
    {
        return Ok((safe_name, bytes, width, height));
    }

    match decode_image_bytes(&bytes) {
        Ok(decoded) => {
            let mut working = if decoded.width() > PHOTO_MAX_DIMENSION
                || decoded.height() > PHOTO_MAX_DIMENSION
            {
                decoded.resize(PHOTO_MAX_DIMENSION, PHOTO_MAX_DIMENSION, FilterType::Triangle)
            } else {
                decoded
            };
            let encode_jpeg = |rgb: &image::RgbImage, q: u8| -> Result<Vec<u8>, String> {
                let mut out = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, q)
                    .encode(
                        rgb.as_raw(),
                        rgb.width(),
                        rgb.height(),
                        image::ExtendedColorType::Rgb8,
                    )
                    .map_err(|e| format!("Nén ảnh JPEG thất bại: {e}"))?;
                Ok(out)
            };

            let mut rgb = flatten_to_rgb_white(&working);
            let mut best_bytes: Option<Vec<u8>> = None;
            for &q in &[88u8, 78, 68, 56] {
                let enc = encode_jpeg(&rgb, q)?;
                let ok_size = enc.len() <= PHOTO_COMPRESS_TARGET_BYTES;
                best_bytes = Some(enc);
                if ok_size {
                    break;
                }
            }
            if best_bytes
                .as_ref()
                .is_some_and(|b| b.len() > PHOTO_COMPRESS_TARGET_BYTES)
            {
                if working.width() > 1920 || working.height() > 1920 {
                    working = working.resize(1920, 1920, FilterType::Triangle);
                    rgb = flatten_to_rgb_white(&working);
                }
                for &q in &[72u8, 60] {
                    let enc = encode_jpeg(&rgb, q)?;
                    let ok_size = enc.len() <= PHOTO_COMPRESS_TARGET_BYTES;
                    best_bytes = Some(enc);
                    if ok_size {
                        break;
                    }
                }
            }
            let encoded = best_bytes.ok_or_else(|| "Nén ảnh JPEG thất bại.".to_string())?;
            if encoded.len() > PHOTO_MAX_UPLOAD_BYTES {
                return Err("Ảnh vẫn vượt giới hạn 10 MB của Zalo sau khi nén.".to_string());
            }
            let final_w = rgb.width().max(1);
            let final_h = rgb.height().max(1);
            let jpg_name = replace_filename_ext_jpg(&safe_name);
            Ok((jpg_name, encoded, final_w, final_h))
        }
        Err(_) => {
            if bytes.len() <= PHOTO_MAX_UPLOAD_BYTES {
                Ok((safe_name, bytes, width.max(1), height.max(1)))
            } else {
                Err("Ảnh vượt giới hạn 10 MB và không thể nén tự động.".to_string())
            }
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
) -> Result<(), String> {
    let fail = |error: String| -> Result<(), String> {
        deps.log(format!("[PHOTO] Send failed ({conv_id}): {error}"));
        deps.emit_if_current(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id: conv_id.clone(),
            error: error.clone(),
        });
        Err(error)
    };

    deps.emit_if_current(AppEvent::UploadStatus {
        conv_id: conv_id.clone(),
        message: Some("Đang chuẩn bị ảnh...".to_string()),
    });
    let prep_name = filename.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_photo_upload_payload(&prep_name, bytes, width, height)
    })
    .await
    .unwrap_or_else(|e| Err(format!("Lỗi xử lý ảnh: {e}")));
    let (filename, bytes, width, height) = match prepared {
        Ok(v) => v,
        Err(err) => return fail(err),
    };

    let client_id = gen_client_id();
    let domains = session.domains_for("file", DEFAULT_FILE_DOMAIN);
    let clean_peer = clean_peer_id(&peer_id, is_group);
    let (path, msg_type_num, payload) = if is_group {
        (
            "/api/group/sendpt",
            11,
            json!({
                "clientId": client_id,
                "desc": caption,
                "width": width.max(1),
                "height": height.max(1),
                "grid": clean_peer,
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
                "toid": clean_peer
            }),
        )
    };

    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(s) => s,
        Err(error) => return fail(error),
    };
    let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();

    let mime = mime_for_filename(&filename);
    let (content_type_hdr, body_bytes) =
        build_multipart_file_body("fileContent", &filename, mime, &bytes);

    const MAX_PHOTO_ATTEMPTS: usize = 3;
    const PHOTO_RETRY_BACKOFFS_MS: [u64; 2] = [500, 1200];
    let mut dec_ok: Option<Value> = None;
    let mut last_err: Option<String> = None;

    for attempt in 0..MAX_PHOTO_ATTEMPTS {
        if !deps.is_current_session() {
            return Ok(());
        }
        if attempt > 0 {
            let wait_ms =
                PHOTO_RETRY_BACKOFFS_MS[(attempt - 1).min(PHOTO_RETRY_BACKOFFS_MS.len() - 1)];
            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            if !deps.is_current_session() {
                return Ok(());
            }
        }
        let status_msg = if attempt == 0 {
            "Đang tải ảnh lên...".to_string()
        } else {
            format!(
                "Đang thử gửi lại ảnh ({}/{MAX_PHOTO_ATTEMPTS})...",
                attempt + 1
            )
        };
        deps.emit_if_current(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: Some(status_msg),
        });

        let domain = &domains[attempt % domains.len()];
        let url = format!(
            "{domain}{path}?zpw_ver={API_VERSION}&zpw_type={}&params={enc_q}&type={msg_type_num}",
            session.api_type()
        );
        let cookie_hdr = build_zalo_cookie_header(&deps.cookie_jar, &url, &session.zpw_sek);
        let mut req = deps
            .http
            .post(&url)
            .header(reqwest::header::COOKIE, cookie_hdr)
            .header(reqwest::header::CONTENT_TYPE, content_type_hdr.as_str());
        if attempt > 0 {
            req = req
                .header("nretry", attempt.to_string())
                .header(reqwest::header::CONNECTION, "close");
        }

        let resp = match req.body(body_bytes.clone()).send().await {
            Ok(r) => r,
            Err(e) => {
                deps.log(format!(
                    "[PHOTO] Attempt {}/{MAX_PHOTO_ATTEMPTS} transport error on {} (size={}B, cause={})",
                    attempt + 1,
                    safe_url_diag_str(&url),
                    bytes.len(),
                    reqwest_error_cause_chain(&e),
                ));
                last_err = Some(format_user_http_error("Tải ảnh", &e));
                continue;
            }
        };

        let status = resp.status();
        if !status.is_success() {
            deps.log(format!(
                "[PHOTO] Attempt {}/{MAX_PHOTO_ATTEMPTS} HTTP {status} on {} (size={}B)",
                attempt + 1,
                safe_url_diag_str(&url),
                bytes.len(),
            ));
            let msg = format!("Tải ảnh lên thất bại (HTTP {status}).");
            if is_retryable_http_status(status) && attempt + 1 < MAX_PHOTO_ATTEMPTS {
                last_err = Some(msg);
                continue;
            }
            return fail(msg);
        }

        let body = match resp.text().await {
            Ok(b) => b,
            Err(e) => {
                deps.log(format!(
                    "[PHOTO] Attempt {}/{MAX_PHOTO_ATTEMPTS} body read error on {}: {}",
                    attempt + 1,
                    safe_url_diag_str(&url),
                    reqwest_error_cause_chain(&e),
                ));
                last_err = Some(format_user_http_error("Tải ảnh", &e));
                continue;
            }
        };

        match parse_encrypted_api_response(&session.zpw_enk, &body, true) {
            Ok(v) => {
                dec_ok = Some(v);
                break;
            }
            Err(e) => {
                deps.log(format!(
                    "[PHOTO] Attempt {}/{MAX_PHOTO_ATTEMPTS} server error on {}: {e}",
                    attempt + 1,
                    safe_url_diag_str(&url),
                ));
                if e.contains("error_code=112") && attempt + 1 < MAX_PHOTO_ATTEMPTS {
                    last_err = Some(format!("Gửi ảnh thất bại: {e}"));
                    continue;
                }
                return fail(format!("Gửi ảnh thất bại: {e}"));
            }
        }
    }

    let dec = match dec_ok {
        Some(v) => v,
        None => {
            return fail(last_err.unwrap_or_else(|| "Tải ảnh lên thất bại.".to_string()));
        }
    };
    if !deps.is_current_session() {
        return Ok(());
    }

    let d = dec.get("data").unwrap_or(&dec);
    let msg_id = d
        .get("msgId")
        .or_else(|| d.get("photoId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-photo-{client_id}"));
    let thumb_url = first_valid_image_url(d, &["thumbUrl", "thumb", "normalUrl"], "");
    let mut file_url = first_valid_url(d, &["normalUrl", "hdUrl", "finishedUrl"]);
    if file_url.is_empty() {
        file_url = thumb_url.clone();
    }

    // Instant in-memory UI preview; NEVER persist `local://photo/...` into SQLite.
    let ui_preview_key = if !thumb_url.is_empty() {
        thumb_url.clone()
    } else {
        format!("local://photo/{msg_id}")
    };
    let preview_bytes = bytes;
    if let Ok(Ok((pw, ph, rgba))) = tokio::task::spawn_blocking(move || {
        decode_image_bytes(&preview_bytes).map(|dyn_img| resize_media_rgba(dyn_img, 260))
    })
    .await
    {
        deps.emit_if_current(AppEvent::ImageReady {
            url: ui_preview_key.clone(),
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
    let db_msg = ChatMessage {
        msg_id: msg_id.clone(),
        cli_msg_id: client_id.to_string(),
        conv_id: conv_id.clone(),
        sender_id: session.uid.clone(),
        sender_name: session.display_name.clone(),
        content: content.clone(),
        thumb_url,
        file_url: file_url.clone(),
        quote_preview: String::new(),
        reactions: String::new(),
        timestamp_ms: client_id,
        is_self: true,
        msg_type: "chat.photo".to_string(),
    };
    let ui_msg = ChatMessage {
        thumb_url: ui_preview_key,
        ..db_msg.clone()
    };

    if let Ok(st) = deps.storage.lock() {
        if deps.is_current_session() {
            let _ = st.insert_message(&db_msg);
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
    }
    deps.log(format!("[MEDIA] Photo sent to {conv_id} (msg_id={msg_id})"));
    deps.emit_if_current(AppEvent::UploadStatus {
        conv_id,
        message: None,
    });
    deps.emit_if_current(AppEvent::MessageSent(ui_msg));
    Ok(())
}

const ASYNC_CHUNK_RETRY_BACKOFFS_MS: [u64; 3] = [700, 1500, 2500];

struct ParsedAsyncChunkResp {
    is_duplicate: bool,
    #[allow(dead_code)]
    finished: bool,
    file_id_val: Option<Value>,
    file_id_str: String,
    url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AsyncChunkErrKind {
    RetryableServer112,
    RetryableTransient,
    Fatal,
}

#[derive(Debug, Clone)]
struct AsyncChunkError {
    kind: AsyncChunkErrKind,
    inner_code: Option<i64>,
    message: String,
}

impl std::fmt::Display for AsyncChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn clean_peer_id(peer_id: &str, is_group: bool) -> &str {
    let trimmed = peer_id.trim();
    if is_group {
        trimmed.trim_start_matches('g').trim()
    } else {
        trimmed.trim_start_matches('u').trim()
    }
}

fn sanitize_upload_filename(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|ch| match ch {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "file.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn check_restricted_upload_file(session: &SessionInfo, filename: &str) -> Result<(), String> {
    let trimmed = filename.trim();
    let Some(dot_idx) = trimmed.rfind('.') else {
        return Ok(());
    };
    if dot_idx == 0 || dot_idx + 1 >= trimmed.len() {
        return Ok(());
    }
    let ext_lower = trimmed[dot_idx + 1..].trim().to_ascii_lowercase();
    if session.is_restricted_file_ext(&ext_lower) {
        let blocked = session.all_restricted_file_exts().join(", ");
        return Err(format!(
            "Zalo không hỗ trợ gửi trực tiếp tệp .{ext_lower} (định dạng bị chặn: {blocked}). Hãy nén tệp thành .zip hoặc .7z rồi gửi lại."
        ));
    }
    Ok(())
}

fn build_zalo_cookie_header(
    cookie_jar: &reqwest::cookie::Jar,
    target_url: &str,
    zpw_sek: &str,
) -> String {
    let jar_chat = url::Url::parse("https://chat.zalo.me/")
        .ok()
        .and_then(|u| cookie_jar.cookies(&u))
        .and_then(|v| v.to_str().ok().map(|s| s.to_string()));
    let jar_target = url::Url::parse(target_url)
        .ok()
        .and_then(|u| cookie_jar.cookies(&u))
        .and_then(|v| v.to_str().ok().map(|s| s.to_string()));
    let (header, _) = build_backup_cookie_header(&[jar_chat, jar_target], zpw_sek);
    header
}

enum UploadPayloadSource {
    Memory(Vec<u8>),
    DiskFile { path: PathBuf, len: u64 },
}

impl UploadPayloadSource {
    fn total_size(&self) -> u64 {
        match self {
            Self::Memory(bytes) => bytes.len() as u64,
            Self::DiskFile { len, .. } => *len,
        }
    }

    async fn read_range(&self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let want = end.saturating_sub(start) as usize;
        match self {
            Self::Memory(bytes) => {
                let s = (start as usize).min(bytes.len());
                let e = (end as usize).min(bytes.len());
                Ok(bytes[s..e].to_vec())
            }
            Self::DiskFile { path, .. } => {
                let path = path.clone();
                tokio::task::spawn_blocking(move || {
                    let mut f = std::fs::File::open(&path)
                        .map_err(|e| format!("Không đọc được tệp: {e}"))?;
                    f.seek(SeekFrom::Start(start))
                        .map_err(|e| format!("Không đọc được vị trí tệp: {e}"))?;
                    let mut buf = vec![0u8; want];
                    let mut filled = 0usize;
                    while filled < want {
                        let n = f
                            .read(&mut buf[filled..])
                            .map_err(|e| format!("Lỗi đọc dữ liệu tệp: {e}"))?;
                        if n == 0 {
                            break;
                        }
                        filled += n;
                    }
                    buf.truncate(filled);
                    Ok::<Vec<u8>, String>(buf)
                })
                .await
                .unwrap_or_else(|e| Err(format!("Lỗi tác vụ đọc phần tệp: {e}")))
            }
        }
    }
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
    let safe_name = sanitize_upload_filename(filename);
    let clean_id = clean_peer_id(peer_id, is_group);
    let mut obj = json!({
        "totalChunk": total_chunk,
        "fileName": safe_name,
        "clientId": client_id,
        "totalSize": total_size,
        "imei": imei,
        "chunkId": chunk_id,
    });
    if let Some(map) = obj.as_object_mut() {
        if is_group {
            map.insert("grid".to_string(), Value::String(clean_id.to_string()));
        } else {
            map.insert("toid".to_string(), Value::String(clean_id.to_string()));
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
    let safe_name = sanitize_upload_filename(filename);
    let clean_id = clean_peer_id(peer_id, is_group);
    let ext = zalo_file_extension(&safe_name);
    let mut obj = json!({
        "fileId": file_id_val,
        "fileUrl": file_url,
        "checksum": checksum,
        "checksumSha": "",
        "extension": ext,
        "totalSize": total_size,
        "fileName": safe_name,
        "clientId": client_id,
        "fType": 1,
        "ttl": 0,
        "zsource": -1,
    });
    if let Some(map) = obj.as_object_mut() {
        if is_group {
            map.insert("grid".to_string(), Value::String(clean_id.to_string()));
        } else {
            map.insert("toid".to_string(), Value::String(clean_id.to_string()));
            map.insert("imei".to_string(), Value::String(imei.to_string()));
        }
    }
    obj
}

fn parse_asyncfile_chunk_response(
    session: &SessionInfo,
    body: &str,
) -> Result<ParsedAsyncChunkResp, AsyncChunkError> {
    let root: Value = serde_json::from_str(body).map_err(|e| AsyncChunkError {
        kind: AsyncChunkErrKind::Fatal,
        inner_code: None,
        message: format!("Phản hồi tải chunk không phải JSON ({e})"),
    })?;
    let outer_ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if outer_ec != 0 {
        let em = root
            .get("error_message")
            .and_then(|v| v.as_str())
            .unwrap_or("Upload failed");
        let kind = if outer_ec == 112 {
            AsyncChunkErrKind::RetryableServer112
        } else {
            AsyncChunkErrKind::Fatal
        };
        return Err(AsyncChunkError {
            kind,
            inner_code: Some(outer_ec),
            message: format!("Tải chunk thất bại error_code={outer_ec}: {em}"),
        });
    }

    let inner = decode_inner_envelope(session, &root);
    if inner.is_null() {
        return Err(AsyncChunkError {
            kind: AsyncChunkErrKind::Fatal,
            inner_code: None,
            message: "Giải mã dữ liệu phản hồi tải chunk thất bại.".to_string(),
        });
    }
    let inner_ec = inner.get("error_code").and_then(val_to_i64);
    if let Some(ec) = inner_ec {
        if ec != 0 && ec != 1 {
            let em = inner
                .get("error_message")
                .and_then(|v| v.as_str())
                .unwrap_or("Chunk upload failed");
            let kind = if ec == 112 {
                AsyncChunkErrKind::RetryableServer112
            } else {
                AsyncChunkErrKind::Fatal
            };
            return Err(AsyncChunkError {
                kind,
                inner_code: Some(ec),
                message: format!("Tải chunk thất bại (inner error_code={ec}): {em}"),
            });
        }
    } else if inner.get("data").is_none()
        && inner.get("fileId").is_none()
        && inner.get("clientFileId").is_none()
    {
        return Err(AsyncChunkError {
            kind: AsyncChunkErrKind::Fatal,
            inner_code: None,
            message: "Phản hồi tải chunk thiếu error_code nội bộ.".to_string(),
        });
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
    cookie_jar: &reqwest::cookie::Jar,
    session: &SessionInfo,
    url: &str,
    filename: &str,
    chunk: &[u8],
    retry_count: u32,
) -> Result<ParsedAsyncChunkResp, AsyncChunkError> {
    let (content_type_hdr, body_bytes) =
        build_multipart_file_body("chunkContent", filename, "application/octet-stream", chunk);
    let cookie_hdr = build_zalo_cookie_header(cookie_jar, url, &session.zpw_sek);
    let mut req = http
        .post(url)
        .header(reqwest::header::COOKIE, cookie_hdr)
        .header(reqwest::header::CONTENT_TYPE, content_type_hdr);
    if retry_count > 0 {
        req = req
            .header("nretry", retry_count.to_string())
            .header(reqwest::header::CONNECTION, "close");
    }
    let resp = req
        .body(body_bytes)
        .send()
        .await
        .map_err(|e| AsyncChunkError {
            kind: AsyncChunkErrKind::RetryableTransient,
            inner_code: None,
            message: format_user_http_error("Tải tệp", &e),
        })?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| AsyncChunkError {
        kind: AsyncChunkErrKind::RetryableTransient,
        inner_code: None,
        message: format_user_http_error("Tải tệp", &e),
    })?;
    if !status.is_success() {
        let kind = if is_retryable_http_status(status) {
            AsyncChunkErrKind::RetryableTransient
        } else {
            AsyncChunkErrKind::Fatal
        };
        return Err(AsyncChunkError {
            kind,
            inner_code: None,
            message: format!("Tải tệp HTTP {status}"),
        });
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
        deps.emit_if_current(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id: conv_id.clone(),
            error,
        });
    };

    let raw_filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "file.bin".to_string());
    let filename = sanitize_upload_filename(&raw_filename);
    if let Err(err) = check_restricted_upload_file(&session, &filename) {
        fail(err);
        return;
    }

    let max_bytes = session.max_file_size_bytes();
    let max_mb = max_bytes / (1024 * 1024);
    let read_res = tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).map_err(|e| format!("Không đọc được tệp: {e}"))?;
        if !meta.is_file() {
            return Err("Đường dẫn được chọn không phải tệp hợp lệ.".to_string());
        }
        let len = meta.len();
        if len == 0 {
            return Err("Không thể gửi tệp rỗng (0 byte).".to_string());
        }
        if len > max_bytes {
            return Err(format!("Tệp vượt giới hạn {max_mb} MB của Zalo."));
        }
        let mut file =
            std::fs::File::open(&path).map_err(|e| format!("Không đọc được tệp: {e}"))?;
        let mut hasher = Md5::new();
        let mut buf = [0u8; 64 * 1024];
        let mut hashed = 0u64;
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("Lỗi đọc tệp để tính MD5: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            hashed = hashed.saturating_add(n as u64);
        }
        if hashed == 0 {
            return Err("Không thể gửi tệp rỗng (0 byte).".to_string());
        }
        let checksum = hex::encode(hasher.finalize());
        Ok::<(PathBuf, u64, String), String>((path, hashed, checksum))
    })
    .await
    .unwrap_or_else(|e| Err(format!("Lỗi tác vụ đọc tệp: {e}")));

    let (verified_path, total_len, checksum) = match read_res {
        Ok(res) => res,
        Err(err) => {
            fail(err);
            return;
        }
    };
    let _ = handle_send_file_source(
        deps,
        session,
        conv_id,
        peer_id,
        is_group,
        filename,
        UploadPayloadSource::DiskFile {
            path: verified_path,
            len: total_len,
        },
        checksum,
    )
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
) -> Result<(), String> {
    let clean_name = sanitize_upload_filename(&filename);
    if let Err(err) = check_restricted_upload_file(&session, &clean_name) {
        deps.log(format!("[FILE] Send failed ({conv_id}): {err}"));
        deps.emit_if_current(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id,
            error: err.clone(),
        });
        return Err(err);
    }
    handle_send_file_source(
        deps,
        session,
        conv_id,
        peer_id,
        is_group,
        clean_name,
        UploadPayloadSource::Memory(bytes),
        checksum,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_file_source(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    filename: String,
    source: UploadPayloadSource,
    checksum: String,
) -> Result<(), String> {
    let fail = |error: String| -> Result<(), String> {
        deps.log(format!("[FILE] Send failed ({conv_id}): {error}"));
        deps.emit_if_current(AppEvent::UploadStatus {
            conv_id: conv_id.clone(),
            message: None,
        });
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id: conv_id.clone(),
            error: error.clone(),
        });
        Err(error)
    };

    let filename = sanitize_upload_filename(&filename);
    if let Err(err) = check_restricted_upload_file(&session, &filename) {
        return fail(err);
    }

    let total_size = source.total_size();
    if total_size == 0 {
        return fail("Không thể gửi tệp rỗng (0 byte).".to_string());
    }
    let max_bytes = session.max_file_size_bytes();
    if total_size > max_bytes {
        let max_mb = max_bytes / (1024 * 1024);
        return fail(format!("Tệp vượt giới hạn {max_mb} MB của Zalo."));
    }

    let chunk_size = session.upload_chunk_size().max(64_000);
    let total_chunk = (total_size as usize).div_ceil(chunk_size).max(1);
    let domains = session.domains_for("file", DEFAULT_FILE_DOMAIN);
    let (upload_ep, msg_ep, msg_type_num) = if is_group {
        ("/api/group/asyncfile/upload", "/api/group/asyncfile/msg", 11u8)
    } else {
        ("/api/message/asyncfile/upload", "/api/message/asyncfile/msg", 2u8)
    };
    let clean_peer = clean_peer_id(&peer_id, is_group).to_string();
    let file_ext = zalo_file_extension(&filename);

    deps.log(format!(
        "[FILE] Uploading '{filename}' (ext='{}', size={total_size}, chunks={total_chunk}, chunk_size={chunk_size}, api_type={}, domains={}) to {conv_id}",
        if file_ext.is_empty() { "none" } else { &file_ext },
        session.api_type(),
        domains.len(),
    ));
    deps.emit_if_current(AppEvent::UploadStatus {
        conv_id: conv_id.clone(),
        message: Some(format!("Đang tải tệp '{filename}'...")),
    });

    let mut client_id = gen_client_id();
    let mut final_url = String::new();
    let mut final_file_id_val: Option<Value> = None;
    let mut final_file_id_str = String::new();
    let mut last_chunk_url = String::new();
    let mut last_chunk_bytes: Vec<u8> = Vec::new();
    let mut active_domain = domains
        .first()
        .cloned()
        .unwrap_or_else(|| DEFAULT_FILE_DOMAIN.to_string());

    'upload_session: for session_attempt in 0..=1 {
        final_url.clear();
        final_file_id_val = None;
        final_file_id_str.clear();
        last_chunk_url.clear();
        last_chunk_bytes.clear();

        for chunk_id in 1..=total_chunk {
            if !deps.is_current_session() {
                return Err("Phiên đã thay đổi.".to_string());
            }
            if total_chunk > 1 && (chunk_id == 1 || chunk_id % 4 == 0 || chunk_id == total_chunk) {
                deps.emit_if_current(AppEvent::UploadStatus {
                    conv_id: conv_id.clone(),
                    message: Some(format!("Đang tải '{filename}' ({chunk_id}/{total_chunk})...")),
                });
            }
            let start = ((chunk_id - 1) as u64).saturating_mul(chunk_size as u64);
            let end = start.saturating_add(chunk_size as u64).min(total_size);
            let chunk_bytes = match source.read_range(start, end).await {
                Ok(b) if !b.is_empty() => b,
                Ok(_) => return fail(format!("Chunk {chunk_id}/{total_chunk}: Phần dữ liệu tệp rỗng.")),
                Err(e) => return fail(format!("Chunk {chunk_id}/{total_chunk}: {e}")),
            };

            let upload_params = build_asyncfile_upload_params(
                &clean_peer,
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
                Err(err) => return fail(err),
            };
            let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();

            const MAX_ATTEMPTS: usize = 4;
            let mut chunk_ok: Option<ParsedAsyncChunkResp> = None;
            let mut last_err: Option<AsyncChunkError> = None;

            for attempt in 0..MAX_ATTEMPTS {
                if !deps.is_current_session() {
                    return Err("Phiên đã thay đổi.".to_string());
                }
                let domain_candidate = if chunk_id == 1 {
                    &domains[attempt % domains.len()]
                } else {
                    &active_domain
                };
                let chunk_url = format!(
                    "{domain_candidate}{upload_ep}?zpw_ver={API_VERSION}&zpw_type={}&params={enc_q}&type={msg_type_num}",
                    session.api_type()
                );

                match post_asyncfile_chunk(
                    &deps.http,
                    &deps.cookie_jar,
                    &session,
                    &chunk_url,
                    &filename,
                    &chunk_bytes,
                    attempt as u32,
                )
                .await
                {
                    Ok(p) => {
                        if chunk_id == 1 {
                            active_domain = domain_candidate.clone();
                        }
                        last_chunk_url = chunk_url;
                        last_chunk_bytes = chunk_bytes;
                        chunk_ok = Some(p);
                        break;
                    }
                    Err(err) => {
                        let retryable = matches!(
                            err.kind,
                            AsyncChunkErrKind::RetryableServer112 | AsyncChunkErrKind::RetryableTransient
                        );
                        deps.log(format!(
                            "[FILE] Chunk {chunk_id}/{total_chunk} attempt {}/{MAX_ATTEMPTS} failed on {} (code={:?}, ext='{}', api_type={}): {}",
                            attempt + 1,
                            safe_url_diag_str(&chunk_url),
                            err.inner_code,
                            if file_ext.is_empty() { "none" } else { &file_ext },
                            session.api_type(),
                            err.message,
                        ));
                        last_err = Some(err);
                        if !retryable {
                            break;
                        }
                        if attempt + 1 < MAX_ATTEMPTS {
                            let wait_ms = ASYNC_CHUNK_RETRY_BACKOFFS_MS[attempt];
                            tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                        }
                    }
                }
            }

            let parsed = match chunk_ok {
                Some(p) => p,
                None => {
                    let err = last_err.unwrap_or(AsyncChunkError {
                        kind: AsyncChunkErrKind::Fatal,
                        inner_code: None,
                        message: "Tải chunk thất bại không rõ nguyên nhân".to_string(),
                    });
                    if chunk_id == 1
                        && session_attempt == 0
                        && err.kind == AsyncChunkErrKind::RetryableServer112
                    {
                        client_id = gen_client_id();
                        deps.log(format!(
                            "[FILE] Chunk 1/total={total_chunk} got error_code=112 across {MAX_ATTEMPTS} attempts; regenerating clientId={client_id} and restarting upload"
                        ));
                        continue 'upload_session;
                    }
                    if err.kind == AsyncChunkErrKind::RetryableServer112 {
                        return fail(format!(
                            "Chunk {chunk_id}/{total_chunk}: Máy chủ Zalo từ chối tải tệp (error_code=112). Nếu là file thực thi/script hoặc tên có ký tự đặc biệt, hãy nén thành .zip rồi gửi lại."
                        ));
                    }
                    return fail(format!("Chunk {chunk_id}/{total_chunk}: {}", err.message));
                }
            };

            if chunk_id == 1
                && parsed.is_duplicate
                && parsed.file_id_str.is_empty()
                && parsed.url.is_empty()
                && session_attempt == 0
            {
                client_id = gen_client_id();
                deps.log(format!(
                    "[FILE] Chunk 1 returned duplicate (error_code=1) without fileId/url; regenerating clientId={client_id}"
                ));
                continue 'upload_session;
            }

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
        break;
    }

    let Some(file_id_val) = final_file_id_val.filter(|_| !final_file_id_str.is_empty()) else {
        return fail("Máy chủ không trả về fileId sau khi tải đủ các phần tệp.".to_string());
    };

    if final_url.is_empty() {
        deps.emit_if_current(AppEvent::UploadStatus {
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
                    if !deps.is_current_session() {
                        deps.async_files.cleanup_closed_waiters(&final_file_id_str);
                        return Err("Phiên đã thay đổi.".to_string());
                    }
                    let received_url = tokio::select! {
                        res = &mut rx => res.ok(),
                        _ = tokio::time::sleep(Duration::from_secs(*wait_secs)) => None,
                    };
                    if let Some(url) = received_url.filter(|s| !s.is_empty()) {
                        final_url = url;
                        break;
                    }
                    if attempt_idx + 1 < schedule.len()
                        && !last_chunk_url.is_empty()
                        && !last_chunk_bytes.is_empty()
                    {
                        deps.log(format!(
                            "[FILE] Replaying final chunk for fileId={final_file_id_str} (attempt {}/3)",
                            attempt_idx + 1
                        ));
                        if let Ok(replayed) = post_asyncfile_chunk(
                            &deps.http,
                            &deps.cookie_jar,
                            &session,
                            &last_chunk_url,
                            &filename,
                            &last_chunk_bytes,
                            (attempt_idx + 1) as u32,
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
        return fail(
            "Hết thời gian chờ máy chủ hoàn tất tệp (file_done timeout). Vui lòng thử gửi lại."
                .to_string(),
        );
    }

    let msg_url = format!(
        "{active_domain}{msg_ep}?zpw_ver={API_VERSION}&zpw_type={}",
        session.api_type()
    );
    let msg_payload = build_asyncfile_msg_params(
        &clean_peer,
        is_group,
        &file_id_val,
        &final_url,
        &checksum,
        &filename,
        total_size,
        client_id,
        &session.imei,
    );

    let dec = match post_form_encrypted_checked(&deps.http, &session, &msg_url, &msg_payload).await {
        Ok(v) => v,
        Err(first_err)
            if first_err.contains("error_code=112") || first_err.contains("Network err") =>
        {
            deps.log(format!(
                "[FILE] Retrying {msg_ep} once after transient error: {first_err}"
            ));
            tokio::time::sleep(Duration::from_millis(800)).await;
            if !deps.is_current_session() {
                return Err("Phiên đã thay đổi.".to_string());
            }
            match post_form_encrypted_checked(&deps.http, &session, &msg_url, &msg_payload).await {
                Ok(v) => v,
                Err(err) => return fail(format!("Gửi tệp thất bại ({msg_ep}): {err}")),
            }
        }
        Err(err) => return fail(format!("Gửi tệp thất bại ({msg_ep}): {err}")),
    };
    if !deps.is_current_session() {
        return Ok(());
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
        if deps.is_current_session() {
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
    }
    deps.log(format!(
        "[MEDIA] File '{filename}' sent via asyncfile to {conv_id} (msg_id={}, chunks={total_chunk})",
        msg.msg_id
    ));
    deps.emit_if_current(AppEvent::UploadStatus {
        conv_id,
        message: None,
    });
    deps.emit_if_current(AppEvent::MessageSent(msg));
    Ok(())
}

async fn emit_local_conversation_media(
    deps: &WorkerDeps,
    conv_id: &str,
    kind: ConvMediaKind,
    remote_syncing: bool,
) {
    if !deps.is_current_session() {
        return;
    }
    let storage = deps.storage.clone();
    let cid = conv_id.to_string();
    let loaded = tokio::task::spawn_blocking(move || {
        with_read_only_storage(&storage, |st| {
            let items = st.load_conv_media(&cid, kind, 400).unwrap_or_default();
            let total_in_conv = st.count_messages_for_conv(&cid);
            (items, total_in_conv)
        })
    })
    .await
    .ok()
    .flatten();

    if let Some((items, total_in_conv)) = loaded {
        deps.emit_if_current(AppEvent::ConversationMediaLoaded {
            conv_id: conv_id.to_string(),
            kind,
            items,
            total_in_conv,
            remote_syncing,
        });
    }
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
    if !deps.is_current_session() {
        return;
    }
    let is_send2me = session.as_ref().is_some_and(|sess| {
        !sess.send2me_id.is_empty() && (conv_id == sess.send2me_id || peer_id == sess.send2me_id)
    });
    let can_fetch_remote = fetch_remote && session.is_some() && (is_group || is_send2me);

    emit_local_conversation_media(&deps, &conv_id, kind, can_fetch_remote).await;
    if !fetch_remote {
        return;
    }

    let Some(sess) = session else {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Chưa đăng nhập — không thể đồng bộ kho media từ máy chủ.".to_string(),
            is_error: true,
        });
        return;
    };

    // Never call group `/api/cm/getrecentv2` with a 1-1 user `peer_id` as `groupId`.
    if !is_group && !is_send2me {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Kho media/file của chat 1-1 đồng bộ từ tin nhắn đã tải & Đồng bộ từ điện thoại."
                .to_string(),
            is_error: false,
        });
        return;
    }

    let remote_res = if is_group {
        fetch_group_mediastore_list_all(&deps.http, &sess, &conv_id, &peer_id, 5).await
    } else {
        fetch_send2me_mediastore_list_all(&deps.http, &sess, &conv_id, &peer_id, 5).await
    };

    if !deps.is_current_session() {
        return;
    }

    match remote_res {
        Ok(fetched) => {
            let added_count = fetched.len();
            if !fetched.is_empty() {
                if let Ok(mut st) = deps.storage.lock() {
                    if !deps.is_current_session() {
                        return;
                    }
                    let _ = st.insert_messages_batch(&fetched);
                    st.backfill_missing_sender_names();
                    st.reconcile_conversation_by_id(&conv_id);
                }
            }
            emit_local_conversation_media(&deps, &conv_id, kind, false).await;
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Đã đồng bộ kho media/file ({added_count} mục từ máy chủ)"),
                is_error: false,
            });
        }
        Err(e) => {
            emit_local_conversation_media(&deps, &conv_id, kind, false).await;
            deps.emit_if_current(AppEvent::ToastNotice {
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
    if !deps.is_current_session() {
        return;
    }
    match fetch_group_info_json(&deps.http, &session, &peer_id).await {
        Ok(g) => {
            if !deps.is_current_session() {
                return;
            }
            let (total_members, members) = parse_group_members_response(&g);
            let prof_batch: Vec<(String, String, String)> = members
                .iter()
                .map(|m| (m.uid.clone(), m.name.clone(), m.avatar_url.clone()))
                .collect();
            if !prof_batch.is_empty() {
                if let Ok(mut st) = deps.storage.lock() {
                    if deps.is_current_session() {
                        let _ = st.upsert_user_profiles(&prof_batch);
                    }
                }
            }
            deps.emit_if_current(AppEvent::GroupMembersLoaded {
                conv_id,
                total_members,
                members,
            });
        }
        Err(e) => {
            deps.log(format!("[GROUP] Load members failed ({conv_id}): {e}"));
            let err_msg = format!("Không tải được danh sách thành viên: {e}");
            deps.emit_if_current(AppEvent::GroupMembersFailed {
                conv_id,
                error: err_msg.clone(),
            });
            deps.emit_if_current(AppEvent::ToastNotice {
                message: err_msg,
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
    let url = format!("{domain}/api/pinconvers/updatev2?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());
    let payload = build_pin_conversation_payload(&peer_id, is_group, pin);
    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if !deps.is_current_session() {
                return;
            }
            if let Ok(st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.set_conversation_pinned(&conv_id, pin);
                    if let Ok(convs) = st.load_conversations() {
                        deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
                    }
                }
            }
            deps.emit_if_current(AppEvent::ToastNotice {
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
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Cập nhật ghim thất bại: {e}"),
                is_error: true,
            });
        }
    }
}

pub fn map_msg_type_to_cli_msg_type(msg_type: &str) -> i32 {
    let mt = msg_type.trim().to_ascii_lowercase();
    if mt.starts_with("chat.photo") {
        cli_msg_type::PHOTO
    } else if mt.starts_with("chat.video") {
        cli_msg_type::VIDEO
    } else if mt == "share.file" || mt.contains("file") {
        cli_msg_type::FILE
    } else if mt.contains("sticker") {
        cli_msg_type::STICKER
    } else if mt.contains("voice") {
        cli_msg_type::VOICE
    } else if mt.contains("gif") {
        cli_msg_type::GIF
    } else if mt.contains("doodle") {
        cli_msg_type::DOODLE
    } else if mt.contains("location") {
        cli_msg_type::LOCATION
    } else if mt == "chat.recommended" {
        cli_msg_type::CONTACT
    } else if mt == "chat.link" {
        cli_msg_type::LINK
    } else {
        cli_msg_type::TEXT
    }
}

pub fn build_pin_message_topic_params(msg: &ChatMessage, self_uid: &str) -> Value {
    let sender_uid = if msg.is_self || msg.sender_id.trim().is_empty() || msg.sender_id.trim() == "0" {
        self_uid.trim()
    } else {
        msg.sender_id.trim()
    };
    let cli_id = if msg.cli_msg_id.trim().is_empty() {
        msg.msg_id.trim()
    } else {
        msg.cli_msg_id.trim()
    };
    let mapped_type = map_msg_type_to_cli_msg_type(&msg.msg_type);
    let title = msg.content.trim().to_string();
    let mut obj = serde_json::Map::new();
    obj.insert("client_msg_id".to_string(), json!(cli_id));
    obj.insert("global_msg_id".to_string(), json!(msg.msg_id.trim()));
    obj.insert("senderUid".to_string(), json!(sender_uid));
    obj.insert("senderName".to_string(), json!(msg.sender_name.trim()));
    obj.insert("title".to_string(), json!(title));
    obj.insert("msg_type".to_string(), json!(mapped_type));
    if !msg.thumb_url.trim().is_empty() && is_safe_http_url(msg.thumb_url.trim()) {
        obj.insert("thumb".to_string(), json!(msg.thumb_url.trim()));
    }
    if !msg.file_url.trim().is_empty()
        && is_safe_http_url(msg.file_url.trim())
        && (msg.msg_type == "chat.recommended" || msg.msg_type == "chat.link")
    {
        obj.insert("href".to_string(), json!(msg.file_url.trim()));
    }
    Value::Object(obj)
}

fn fallback_pinned_preview(topic_type: i32, cli_type: Option<i64>, msg_type_str: &str) -> String {
    if topic_type == board_topic_type::POLL {
        return "[Bình chọn]".to_string();
    }
    if topic_type == board_topic_type::REMINDER {
        return "[Nhắc hẹn]".to_string();
    }
    if topic_type == board_topic_type::LINK {
        return "[Liên kết]".to_string();
    }
    match cli_type.map(|v| v as i32) {
        Some(cli_msg_type::PHOTO) => "[Hình ảnh]".to_string(),
        Some(cli_msg_type::VIDEO) => "[Video]".to_string(),
        Some(cli_msg_type::FILE) => "[Tập tin]".to_string(),
        Some(cli_msg_type::STICKER) => "[Sticker]".to_string(),
        Some(cli_msg_type::VOICE) => "[Tin nhắn thoại]".to_string(),
        Some(cli_msg_type::GIF) => "[GIF]".to_string(),
        Some(cli_msg_type::LOCATION) => "[Vị trí]".to_string(),
        Some(cli_msg_type::DOODLE) => "[Hình vẽ]".to_string(),
        Some(cli_msg_type::LINK) => "[Liên kết]".to_string(),
        _ => {
            let lower = msg_type_str.trim().to_ascii_lowercase();
            if lower.contains("photo") {
                "[Hình ảnh]".to_string()
            } else if lower.contains("video") {
                "[Video]".to_string()
            } else if lower.contains("file") {
                "[Tập tin]".to_string()
            } else if lower.contains("sticker") {
                "[Sticker]".to_string()
            } else if lower.contains("voice") {
                "[Tin nhắn thoại]".to_string()
            } else if lower.contains("location") {
                "[Vị trí]".to_string()
            } else {
                "Tin nhắn đã ghim".to_string()
            }
        }
    }
}

fn is_generic_pin_preview(s: &str) -> bool {
    matches!(
        s.trim(),
        "" | "Tin nhắn đã ghim"
            | "[Hình ảnh]"
            | "[Video]"
            | "[Tập tin]"
            | "[Sticker]"
            | "[Tin nhắn thoại]"
            | "[GIF]"
            | "[Vị trí]"
            | "[Hình vẽ]"
            | "[Liên kết]"
            | "[Bình chọn]"
            | "[Nhắc hẹn]"
    )
}

pub fn parse_pinned_topics_response(
    conv_id: &str,
    dec_val: &Value,
    is_group: bool,
) -> (Vec<PinnedMessage>, i64) {
    let canon_cid = canonical_conv_id(conv_id, is_group);
    let mut board_version = dec_val
        .get("boardVersion")
        .or_else(|| dec_val.get("version"))
        .and_then(val_to_i64)
        .unwrap_or(0);

    let mut cur = dec_val;
    let mut owned_layer: Value;
    for _ in 0..2 {
        if let Some(bv) = cur
            .get("boardVersion")
            .or_else(|| cur.get("version"))
            .and_then(val_to_i64)
        {
            board_version = board_version.max(bv);
        }
        if cur.get("items").and_then(|v| v.as_array()).is_some()
            || cur.get("topics").and_then(|v| v.as_array()).is_some()
            || cur.get("data").and_then(|v| v.as_array()).is_some()
            || cur.is_array()
        {
            break;
        }
        match cur.get("data") {
            Some(Value::String(s)) if !s.trim().is_empty() => {
                if let Ok(parsed) = serde_json::from_str::<Value>(s.trim()) {
                    owned_layer = parsed;
                    cur = &owned_layer;
                } else {
                    break;
                }
            }
            Some(v) if v.is_object() || v.is_array() => {
                cur = v;
            }
            _ => break,
        }
    }
    if let Some(bv) = cur
        .get("boardVersion")
        .or_else(|| cur.get("version"))
        .and_then(val_to_i64)
    {
        board_version = board_version.max(bv);
    }

    let arr_opt = cur
        .get("items")
        .and_then(|v| v.as_array())
        .or_else(|| cur.get("topics").and_then(|v| v.as_array()))
        .or_else(|| cur.get("data").and_then(|v| v.as_array()))
        .or_else(|| cur.as_array());

    let Some(arr) = arr_opt else {
        return (Vec::new(), board_version);
    };

    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let topic_id = entry
            .get("id")
            .or_else(|| entry.get("topicId"))
            .map(val_to_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if topic_id.is_empty() {
            continue;
        }
        let topic_type = entry
            .get("type")
            .or_else(|| entry.get("topicType"))
            .and_then(val_to_i64)
            .map(|v| v as i32)
            .unwrap_or(board_topic_type::MESSAGE);

        let raw_time = entry
            .get("editTime")
            .or_else(|| entry.get("createTime"))
            .or_else(|| entry.get("startTime"))
            .and_then(val_to_i64)
            .unwrap_or(0);
        let create_time_ms = normalize_ts_ms(raw_time);

        let creator_id = entry
            .get("creatorId")
            .or_else(|| entry.get("senderId"))
            .map(val_to_str)
            .unwrap_or_default()
            .trim()
            .to_string();

        let (params_val, raw_param_str): (Value, String) = match entry.get("params") {
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => (v, String::new()),
                    Err(_) => (Value::Null, trimmed.to_string()),
                }
            }
            Some(v) if v.is_object() => (v.clone(), String::new()),
            _ => (Value::Null, String::new()),
        };

        let extra_val: Value = match params_val.get("extra") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).unwrap_or(Value::Null),
            Some(v) if v.is_object() => v.clone(),
            _ => Value::Null,
        };

        let msg_id = params_val
            .get("global_msg_id")
            .or_else(|| params_val.get("msgId"))
            .or_else(|| params_val.get("msg_id"))
            .map(val_to_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let cli_msg_id = params_val
            .get("client_msg_id")
            .or_else(|| params_val.get("cliMsgId"))
            .map(val_to_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let sender_id = params_val
            .get("senderUid")
            .or_else(|| params_val.get("senderId"))
            .map(val_to_str)
            .filter(|s| !s.trim().is_empty() && s.trim() != "0")
            .unwrap_or_else(|| creator_id.clone())
            .trim()
            .to_string();
        let sender_name = params_val
            .get("senderName")
            .or_else(|| entry.get("senderName"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        let thumb_raw = params_val
            .get("thumb")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let thumb_url = if is_safe_http_url(thumb_raw) {
            thumb_raw.to_string()
        } else {
            String::new()
        };

        let href_raw = params_val
            .get("href")
            .or_else(|| params_val.get("redirect_url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let href = if is_safe_http_url(href_raw) {
            href_raw.to_string()
        } else {
            String::new()
        };

        let title_candidate = params_val
            .get("linkCaption")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                params_val
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                params_val
                    .get("question")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                params_val
                    .get("desc")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                extra_val
                    .get("fileName")
                    .or_else(|| extra_val.get("name"))
                    .or_else(|| extra_val.get("title"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw_param_str.clone());

        let cli_type_num = params_val.get("msg_type").and_then(val_to_i64);
        let msg_type_str = params_val
            .get("msg_type")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let preview = if !title_candidate.trim().is_empty() {
            title_candidate.trim().to_string()
        } else if !href.is_empty() {
            href.clone()
        } else {
            fallback_pinned_preview(topic_type, cli_type_num, msg_type_str)
        };

        items.push(PinnedMessage {
            topic_id,
            topic_type,
            conv_id: canon_cid.clone(),
            msg_id,
            cli_msg_id,
            sender_id,
            sender_name,
            preview,
            thumb_url,
            href,
            create_time_ms,
            msg_timestamp_ms: 0,
            board_version,
        });
    }

    (items, board_version)
}

fn enrich_pinned_messages_from_storage(
    st: &Storage,
    conv_id: &str,
    self_uid: &str,
    self_display_name: &str,
    items: &mut [PinnedMessage],
) {
    for item in items.iter_mut() {
        if let Some(m) = st.find_message_by_id_or_cli(conv_id, &item.msg_id, &item.cli_msg_id) {
            if item.msg_id.is_empty() {
                item.msg_id = m.msg_id.clone();
            }
            if item.cli_msg_id.is_empty() {
                item.cli_msg_id = m.cli_msg_id.clone();
            }
            item.msg_timestamp_ms = m.timestamp_ms;
            if item.sender_name.trim().is_empty() {
                if m.is_self {
                    item.sender_name = if !self_display_name.trim().is_empty() {
                        self_display_name.trim().to_string()
                    } else {
                        "Bạn".to_string()
                    };
                } else if !m.sender_name.trim().is_empty() {
                    item.sender_name = m.sender_name.trim().to_string();
                }
            }
            if is_generic_pin_preview(&item.preview) && !m.content.trim().is_empty() {
                item.preview = m.content.trim().to_string();
            }
        }
        if item.sender_name.trim().is_empty() && !item.sender_id.trim().is_empty() {
            if item.sender_id.trim() == self_uid.trim() {
                item.sender_name = if !self_display_name.trim().is_empty() {
                    self_display_name.trim().to_string()
                } else {
                    "Bạn".to_string()
                };
            } else if let Some(name) = st.get_user_name(&item.sender_id) {
                item.sender_name = name;
            }
        }
    }
}

fn friend_board_domain(session: &SessionInfo) -> String {
    let gb = session.domain_for("group_board", DEFAULT_GROUP_BOARD_DOMAIN);
    session.domain_for("friend_board", &gb)
}

#[derive(Debug, Clone, PartialEq)]
enum PinnedFetchOutcome {
    Updated {
        items: Vec<PinnedMessage>,
        board_version: i64,
    },
    UpToDate {
        board_version: i64,
    },
}

impl PinnedFetchOutcome {
    fn board_version(&self) -> i64 {
        match self {
            Self::Updated { board_version, .. } | Self::UpToDate { board_version } => *board_version,
        }
    }
}

fn parse_pinned_fetch_outcome(
    conv_id: &str,
    dec: &Value,
    is_group: bool,
    known_version: i64,
) -> Result<PinnedFetchOutcome, String> {
    if dec.get("error_code").and_then(val_to_i64) == Some(265) {
        let bv = dec
            .get("data")
            .and_then(|d| d.get("boardVersion").or_else(|| d.get("version")))
            .or_else(|| dec.get("boardVersion"))
            .or_else(|| dec.get("version"))
            .and_then(val_to_i64)
            .unwrap_or(known_version)
            .max(known_version);
        return Ok(PinnedFetchOutcome::UpToDate { board_version: bv });
    }
    check_inner_error_code(dec)?;
    let (items, board_version) = parse_pinned_topics_response(conv_id, dec, is_group);
    Ok(PinnedFetchOutcome::Updated {
        items,
        board_version,
    })
}

async fn fetch_group_pinned_messages(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    known_version: i64,
) -> Result<PinnedFetchOutcome, String> {
    let clean_gid = clean_peer_id(peer_id, true);
    if clean_gid.is_empty() || clean_gid == "0" {
        return Ok(PinnedFetchOutcome::Updated {
            items: Vec::new(),
            board_version: 0,
        });
    }
    let domain = session.domain_for("group_board", DEFAULT_GROUP_BOARD_DOMAIN);
    let url = format!("{domain}/api/board/pin/list");
    let payload = json!({
        "groupId": clean_gid,
        "boardVersion": known_version.max(0),
        "imei": session.imei,
    });
    let dec = get_encrypted_raw_decoded(http, session, &url, &payload).await?;
    parse_pinned_fetch_outcome(conv_id, &dec, true, known_version)
}

async fn fetch_friend_pinned_messages(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    known_version: i64,
) -> Result<PinnedFetchOutcome, String> {
    let clean_uid = clean_peer_id(peer_id, false);
    if clean_uid.is_empty()
        || clean_uid == "0"
        || clean_uid == session.send2me_id
        || clean_uid == session.uid
    {
        return Ok(PinnedFetchOutcome::Updated {
            items: Vec::new(),
            board_version: 0,
        });
    }
    let domain = friend_board_domain(session);
    let url = format!("{domain}/api/friendboard/list");
    let payload = json!({
        "conversationId": clean_uid,
        "version": known_version.max(0),
    });
    let dec = get_encrypted_raw_decoded(http, session, &url, &payload).await?;
    parse_pinned_fetch_outcome(conv_id, &dec, false, known_version)
}

async fn handle_load_pinned_messages(
    deps: WorkerDeps,
    sess: Option<SessionInfo>,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    force_remote: bool,
) {
    handle_load_pinned_messages_inner(deps, sess, conv_id, peer_id, is_group, force_remote, false)
        .await;
}

async fn handle_load_pinned_messages_inner(
    deps: WorkerDeps,
    sess: Option<SessionInfo>,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    force_remote: bool,
    force_zero_version: bool,
) {
    let self_uid = sess.as_ref().map(|s| s.uid.as_str()).unwrap_or("");
    let self_name = sess.as_ref().map(|s| s.display_name.as_str()).unwrap_or("");

    let mut cached_items: Vec<PinnedMessage> = Vec::new();
    let mut cached_ver: i64 = 0;
    if let Some(Ok((mut items, ver))) = with_read_only_storage(&deps.storage, |st| {
        let (mut items, ver) = st.load_pinned_messages(&conv_id)?;
        enrich_pinned_messages_from_storage(st, &conv_id, self_uid, self_name, &mut items);
        Ok::<(Vec<PinnedMessage>, i64), String>((items, ver))
    }) {
        cached_items = items.clone();
        cached_ver = ver;
        deps.emit_if_current(AppEvent::PinnedMessagesLoaded {
            conv_id: conv_id.clone(),
            items: std::mem::take(&mut items),
            board_version: ver,
        });
    }

    if !force_remote {
        return;
    }
    let Some(session) = sess else {
        return;
    };
    let req_ver = if force_zero_version { 0 } else { cached_ver };
    let fetched = if is_group {
        fetch_group_pinned_messages(&deps.http, &session, &conv_id, &peer_id, req_ver).await
    } else {
        fetch_friend_pinned_messages(&deps.http, &session, &conv_id, &peer_id, req_ver).await
    };
    match fetched {
        Ok(PinnedFetchOutcome::Updated {
            mut items,
            board_version: ver,
        }) => {
            if !deps.is_current_session() {
                return;
            }
            if let Ok(mut st) = deps.storage.lock() {
                if !deps.is_current_session() {
                    return;
                }
                enrich_pinned_messages_from_storage(
                    &st,
                    &conv_id,
                    &session.uid,
                    &session.display_name,
                    &mut items,
                );
                let _ = st.replace_pinned_messages(&conv_id, &items, ver);
            }
            deps.emit_if_current(AppEvent::PinnedMessagesLoaded {
                conv_id,
                items,
                board_version: ver,
            });
        }
        Ok(PinnedFetchOutcome::UpToDate { board_version: ver }) => {
            if !deps.is_current_session() {
                return;
            }
            if cached_ver == 0 && cached_items.is_empty() {
                deps.emit_if_current(AppEvent::PinnedMessagesLoaded {
                    conv_id,
                    items: Vec::new(),
                    board_version: ver,
                });
            } else {
                if ver != cached_ver {
                    if let Ok(mut st) = deps.storage.lock() {
                        if deps.is_current_session() {
                            let _ = st.replace_pinned_messages(&conv_id, &cached_items, ver);
                        }
                    }
                }
                deps.emit_if_current(AppEvent::PinnedMessagesLoaded {
                    conv_id,
                    items: cached_items,
                    board_version: ver,
                });
            }
        }
        Err(e) => {
            deps.log(format!("[PIN-MSG] Fetch error ({conv_id}): {e}"));
        }
    }
}

async fn handle_pin_message(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    mut msg: ChatMessage,
) {
    if msg.msg_id.starts_with("local-") || msg.msg_type == "chat.undo" {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Không thể ghim tin nhắn chưa gửi xong hoặc đã thu hồi.".to_string(),
            is_error: true,
        });
        return;
    }
    if msg.is_self && msg.sender_name.trim().is_empty() && !session.display_name.trim().is_empty() {
        msg.sender_name = session.display_name.trim().to_string();
    }
    let clean_id = clean_peer_id(&peer_id, is_group);
    if clean_id.is_empty()
        || (!is_group && (clean_id == session.send2me_id || clean_id == session.uid))
    {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Hội thoại này chưa hỗ trợ ghim tin nhắn trên Zalo.".to_string(),
            is_error: true,
        });
        return;
    }

    let params_str = build_pin_message_topic_params(&msg, &session.uid).to_string();
    let res = if is_group {
        let domain = session.domain_for("group_board", DEFAULT_GROUP_BOARD_DOMAIN);
        let url = format!(
            "{domain}/api/board/topic/createv2?zpw_ver={API_VERSION}&zpw_type={}",
            session.api_type()
        );
        let payload = json!({
            "grid": clean_id,
            "type": board_topic_type::MESSAGE,
            "color": -16777216i64,
            "emoji": "",
            "startTime": -1,
            "duration": -1,
            "params": params_str,
            "pinAct": 1,
            "repeat": 0,
            "src": -1,
            "imei": session.imei,
        });
        post_form_encrypted_checked(&deps.http, &session, &url, &payload)
            .await
            .map(|_| ())
    } else {
        let domain = friend_board_domain(&session);
        let url = format!("{domain}/api/friendboard/create");
        let cached_ver = with_read_only_storage(&deps.storage, |st| {
            st.load_pinned_messages(&conv_id).map(|(_, v)| v)
        })
        .and_then(|r| r.ok())
        .unwrap_or(0);
        let build_11_payload = |ver: i64| {
            json!({
                "conversationId": clean_id,
                "topic": {
                    "color": -16777216i64,
                    "duration": -1,
                    "emoji": "",
                    "params": params_str,
                    "repeat": 0,
                    "startTime": -1,
                    "type": board_topic_type::MESSAGE,
                    "src": -1,
                    "pinAct": 1,
                },
                "version": ver,
                "lang": "vi",
            })
        };
        let first =
            get_encrypted_checked(&deps.http, &session, &url, &build_11_payload(cached_ver))
                .await
                .map(|_| ());
        if first.is_err() {
            if let Ok(outcome) =
                fetch_friend_pinned_messages(&deps.http, &session, &conv_id, &peer_id, 0).await
            {
                let fresh_ver = outcome.board_version();
                if fresh_ver != cached_ver {
                    get_encrypted_checked(&deps.http, &session, &url, &build_11_payload(fresh_ver))
                        .await
                        .map(|_| ())
                } else {
                    first
                }
            } else {
                first
            }
        } else {
            first
        }
    };

    match res {
        Ok(()) => {
            handle_load_pinned_messages_inner(
                deps.clone(),
                Some(session),
                conv_id,
                peer_id,
                is_group,
                true,
                true,
            )
            .await;
            deps.emit_if_current(AppEvent::ToastNotice {
                message: "Đã ghim tin nhắn".to_string(),
                is_error: false,
            });
        }
        Err(e) => {
            deps.log(format!("[PIN-MSG] Pin failed ({conv_id}): {e}"));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Không thể ghim tin nhắn: {e}"),
                is_error: true,
            });
        }
    }
}

async fn handle_unpin_message(
    deps: WorkerDeps,
    session: SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    topic_id: String,
    topic_type: i32,
) {
    let clean_id = clean_peer_id(&peer_id, is_group);
    if clean_id.is_empty() || topic_id.trim().is_empty() {
        return;
    }
    let cached_ver = with_read_only_storage(&deps.storage, |st| {
        st.load_pinned_messages(&conv_id).map(|(_, v)| v)
    })
    .and_then(|r| r.ok())
    .unwrap_or(0);

    let send_once = |ver: i64| {
        let http = deps.http.clone();
        let sess = session.clone();
        let tid = topic_id.trim().to_string();
        let cid_str = clean_id.to_string();
        async move {
            if is_group {
                let domain = sess.domain_for("group_board", DEFAULT_GROUP_BOARD_DOMAIN);
                let url = format!("{domain}/api/board/unpinv2");
                let payload = json!({
                    "grid": cid_str,
                    "imei": sess.imei,
                    "topic": {
                        "topicId": tid,
                        "topicType": topic_type,
                    },
                    "boardVersion": ver,
                });
                get_encrypted_checked(&http, &sess, &url, &payload).await.map(|_| ())
            } else {
                let domain = friend_board_domain(&sess);
                let url = format!("{domain}/api/friendboard/multi_unpin");
                let payload = json!({
                    "conversationId": cid_str,
                    "topics": [{
                        "topicId": tid,
                        "topicType": topic_type,
                    }],
                    "version": ver,
                    "lang": "vi",
                });
                get_encrypted_checked(&http, &sess, &url, &payload).await.map(|_| ())
            }
        }
    };

    let mut res = send_once(cached_ver).await;
    if res.is_err() {
        let refreshed = if is_group {
            fetch_group_pinned_messages(&deps.http, &session, &conv_id, &peer_id, 0).await
        } else {
            fetch_friend_pinned_messages(&deps.http, &session, &conv_id, &peer_id, 0).await
        };
        if let Ok(outcome) = refreshed {
            let fresh_ver = outcome.board_version();
            if fresh_ver != cached_ver {
                res = send_once(fresh_ver).await;
            }
        }
    }

    match res {
        Ok(()) => {
            handle_load_pinned_messages_inner(
                deps.clone(),
                Some(session),
                conv_id,
                peer_id,
                is_group,
                true,
                true,
            )
            .await;
            deps.emit_if_current(AppEvent::ToastNotice {
                message: "Đã bỏ ghim tin nhắn".to_string(),
                is_error: false,
            });
        }
        Err(e) => {
            deps.log(format!("[PIN-MSG] Unpin failed ({conv_id}): {e}"));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Không thể bỏ ghim: {e}"),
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
    let url = format!("{domain}{ep}?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());
    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if !deps.is_current_session() {
                return;
            }
            if let Ok(st) = deps.storage.lock() {
                if deps.is_current_session() {
                    let _ = st.set_conversation_manual_unread(&conv_id, mark_unread);
                    if let Ok(convs) = st.load_conversations() {
                        deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
                    }
                }
            }
            deps.emit_if_current(AppEvent::ToastNotice {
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
            deps.emit_if_current(AppEvent::ToastNotice {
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
    let clean_peer = clean_peer_id(peer_id, is_group);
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
    let client_id = gen_client_id();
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
        let url = format!("{domain}{ep}?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());
        if let Err(e) = post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
            deps.log(format!("[DELETE] Failed ({conv_id}): {e}"));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Không xóa được tin nhắn: {e}"),
                is_error: true,
            });
            return;
        }
    }

    if !deps.is_current_session() {
        return;
    }
    if let Ok(st) = deps.storage.lock() {
        if deps.is_current_session() {
            let _ = st.delete_message_local(&conv_id, &msg.msg_id, &msg.cli_msg_id);
            st.reconcile_conversation_by_id(&conv_id);
            if let Ok(convs) = st.load_conversations() {
                deps.emit_if_current(AppEvent::ConversationsLoaded(convs));
            }
        }
    }
    deps.emit_if_current(AppEvent::MessageRemoved {
        conv_id,
        msg_id: msg.msg_id,
    });
    deps.emit_if_current(AppEvent::ToastNotice {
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
    zalo_http: &reqwest::Client,
    safe_public_http: &reqwest::Client,
    raw_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let trimmed = raw_url.trim();
    if !is_safe_http_url(trimmed) {
        return Err("Liên kết media chuyển tiếp không hợp lệ.".to_string());
    }
    if !is_allowed_zalo_cookie_url(trimmed) {
        let bytes = fetch_bounded_public_bytes(safe_public_http, trimmed, max_bytes, 5).await?;
        if bytes.is_empty() {
            return Err("Media chuyển tiếp rỗng (0 byte).".to_string());
        }
        return Ok(bytes);
    }
    let resp = zalo_http
        .get(trimmed)
        .timeout(Duration::from_secs(45))
        .send()
        .await
        .map_err(|e| format!("Tải media chuyển tiếp thất bại: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Tải media chuyển tiếp HTTP {}", resp.status()));
    }
    let bytes = read_response_bounded(resp, max_bytes, None)
        .await
        .map_err(|e| format!("Đọc media chuyển tiếp lỗi: {e}"))?;
    if bytes.is_empty() {
        return Err("Media chuyển tiếp rỗng (0 byte).".to_string());
    }
    Ok(bytes)
}

fn prepare_forwarded_photo_upload(raw_bytes: Vec<u8>) -> Result<(String, Vec<u8>, u32, u32), String> {
    if is_jxl_bytes(&raw_bytes) {
        let img = decode_jxl_bytes(&raw_bytes)?;
        let (w, h) = (img.width(), img.height());
        let mut png_out = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_out), ImageFormat::Png)
            .map_err(|e| format!("Không chuyển đổi được ảnh JXL: {e}"))?;
        return Ok(("forwarded_photo.png".to_string(), png_out, w, h));
    }
    let guessed = image::guess_format(&raw_bytes).ok();
    let img = decode_image_bytes(&raw_bytes)?;
    let (w, h) = (img.width(), img.height());
    match guessed {
        Some(ImageFormat::Jpeg) => Ok(("forwarded_photo.jpg".to_string(), raw_bytes, w, h)),
        Some(ImageFormat::Png) => Ok(("forwarded_photo.png".to_string(), raw_bytes, w, h)),
        Some(ImageFormat::Gif) => Ok(("forwarded_photo.gif".to_string(), raw_bytes, w, h)),
        Some(ImageFormat::WebP) => Ok(("forwarded_photo.webp".to_string(), raw_bytes, w, h)),
        _ => {
            let mut png_out = Vec::new();
            img.write_to(&mut Cursor::new(&mut png_out), ImageFormat::Png)
                .map_err(|e| format!("Không chuyển đổi được định dạng ảnh: {e}"))?;
            Ok(("forwarded_photo.png".to_string(), png_out, w, h))
        }
    }
}

async fn handle_forward_message(
    deps: WorkerDeps,
    session: SessionInfo,
    target_conv_id: String,
    target_peer_id: String,
    target_is_group: bool,
    msg: ChatMessage,
) {
    if !deps.is_current_session() {
        return;
    }
    if let Some(coords) = crate::map_view::extract_map_coords(&msg.msg_type, &msg.content, &msg.file_url) {
        let _ = handle_send_location(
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
        match handle_send_message(
            deps.clone(),
            session,
            target_conv_id,
            target_peer_id,
            target_is_group,
            text,
        )
        .await
        {
            Ok(()) => deps.emit_if_current(AppEvent::ToastNotice {
                message: "Đã chuyển tiếp liên kết".to_string(),
                is_error: false,
            }),
            Err(e) => deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Chuyển tiếp liên kết thất bại: {e}"),
                is_error: true,
            }),
        }
        return;
    }

    if is_photo_msg_type(&msg.msg_type) {
        let mut candidate_urls: Vec<String> = Vec::new();
        for raw in [msg.file_url.trim(), msg.thumb_url.trim()] {
            let (http_raw, _, _) = parse_sprite_meta(raw);
            if is_safe_http_url(http_raw) {
                for cand in image_fetch_candidates(http_raw) {
                    if is_safe_http_url(&cand) && !candidate_urls.contains(&cand) {
                        candidate_urls.push(cand);
                    }
                }
            }
        }
        if candidate_urls.is_empty() {
            deps.emit_if_current(AppEvent::ToastNotice {
                message: "Không thể chuyển tiếp ảnh: liên kết hình ảnh không hợp lệ hoặc đã hết hạn."
                    .to_string(),
                is_error: true,
            });
            return;
        }
        let mut prepared_ok: Option<(String, Vec<u8>, u32, u32)> = None;
        let mut first_dl_err: Option<String> = None;
        let mut first_decode_err: Option<String> = None;
        for cand_url in &candidate_urls {
            match download_forward_media_bytes(
                &deps.http,
                &deps.safe_public_http,
                cand_url,
                25 * 1024 * 1024,
            )
            .await
            {
                Ok(bytes) => {
                    let prep =
                        tokio::task::spawn_blocking(move || prepare_forwarded_photo_upload(bytes))
                            .await
                            .unwrap_or_else(|e| Err(format!("Lỗi xử lý ảnh chuyển tiếp: {e}")));
                    match prep {
                        Ok(p) => {
                            prepared_ok = Some(p);
                            break;
                        }
                        Err(e) => {
                            if first_decode_err.is_none() {
                                first_decode_err = Some(e);
                            }
                        }
                    }
                }
                Err(e) => {
                    if first_dl_err.is_none() {
                        first_dl_err = Some(e);
                    }
                }
            }
        }
        let (filename, upload_bytes, w, h) = match prepared_ok {
            Some(p) => p,
            None => {
                let msg = if let Some(e) = first_decode_err {
                    format!("Không giải mã được ảnh chuyển tiếp: {e}")
                } else {
                    format!(
                        "Không tải được ảnh để chuyển tiếp: {}",
                        first_dl_err.unwrap_or_else(|| "lỗi không xác định".to_string())
                    )
                };
                deps.emit_if_current(AppEvent::ToastNotice {
                    message: msg,
                    is_error: true,
                });
                return;
            }
        };
        match handle_send_photo(
            deps.clone(),
            session,
            target_conv_id,
            target_peer_id,
            target_is_group,
            filename,
            upload_bytes,
            w,
            h,
            String::new(),
        )
        .await
        {
            Ok(()) => deps.emit_if_current(AppEvent::ToastNotice {
                message: "Đã chuyển tiếp hình ảnh".to_string(),
                is_error: false,
            }),
            Err(e) => deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Chuyển tiếp hình ảnh thất bại: {e}"),
                is_error: true,
            }),
        }
        return;
    }

    if matches!(msg.msg_type.as_str(), "share.file" | "chat.file") {
        let src_url = msg.file_url.trim();
        if !is_safe_http_url(src_url) {
            deps.emit_if_current(AppEvent::ToastNotice {
                message: "Không thể chuyển tiếp tệp: liên kết tệp không hợp lệ hoặc đã hết hạn."
                    .to_string(),
                is_error: true,
            });
            return;
        }
        let bytes = match download_forward_media_bytes(
            &deps.http,
            &deps.safe_public_http,
            src_url,
            50 * 1024 * 1024,
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                deps.emit_if_current(AppEvent::ToastNotice {
                    message: format!("Không tải được tệp để chuyển tiếp: {e}"),
                    is_error: true,
                });
                return;
            }
        };
        let filename = extract_forwarded_filename(&msg);
        let checksum = hex::encode(Md5::digest(&bytes));
        match handle_send_file_bytes(
            deps.clone(),
            session,
            target_conv_id,
            target_peer_id,
            target_is_group,
            filename,
            bytes,
            checksum,
        )
        .await
        {
            Ok(()) => deps.emit_if_current(AppEvent::ToastNotice {
                message: "Đã chuyển tiếp tệp đính kèm".to_string(),
                is_error: false,
            }),
            Err(e) => deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Chuyển tiếp tệp thất bại: {e}"),
                is_error: true,
            }),
        }
        return;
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
    match handle_send_message(
        deps.clone(),
        session,
        target_conv_id,
        target_peer_id,
        target_is_group,
        forward_text,
    )
    .await
    {
        Ok(()) => deps.emit_if_current(AppEvent::ToastNotice {
            message: "Đã chuyển tiếp tin nhắn".to_string(),
            is_error: false,
        }),
        Err(e) => deps.emit_if_current(AppEvent::ToastNotice {
            message: format!("Chuyển tiếp tin nhắn thất bại: {e}"),
            is_error: true,
        }),
    }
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
    if !deps.is_current_session() {
        return;
    }
    let norm = normalize_vn_phone(&phone);
    if norm.len() < 9 {
        deps.emit_if_current(AppEvent::PhoneLookupResult {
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
        deps.emit_if_current(AppEvent::PhoneLookupResult {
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
            ("zpw_type", session.api_type().to_string()),
            ("params", enc),
        ])
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            deps.emit_if_current(AppEvent::PhoneLookupResult {
                phone,
                result: Err(format!("Lỗi mạng tìm SĐT: {e}")),
            });
            return;
        }
    };
    if !resp.status().is_success() {
        deps.emit_if_current(AppEvent::PhoneLookupResult {
            phone,
            result: Err(format!("Tìm SĐT HTTP {}", resp.status())),
        });
        return;
    }
    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            deps.emit_if_current(AppEvent::PhoneLookupResult {
                phone,
                result: Err(format!("Phản hồi tìm SĐT không hợp lệ ({e})")),
            });
            return;
        }
    };
    let outer_ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if outer_ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("Không tìm thấy");
        deps.emit_if_current(AppEvent::PhoneLookupResult {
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
            deps.emit_if_current(AppEvent::PhoneLookupResult {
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
        deps.emit_if_current(AppEvent::PhoneLookupResult {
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
    if !deps.is_current_session() {
        return;
    }
    if !avatar_url.is_empty() {
        spawn_image_fetch(&deps, avatar_url.clone(), true);
    }
    deps.emit_if_current(AppEvent::PhoneLookupResult {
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
        deps.emit_if_current(AppEvent::MapPlacesLoaded {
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
    match fetch_bounded_public_bytes(&deps.safe_public_http, &url, 1024 * 1024, 3).await {
        Ok(bytes) => {
            let body = String::from_utf8_lossy(&bytes);
            let parsed = crate::map_view::parse_nominatim_json(&body);
            deps.emit_if_current(AppEvent::MapPlacesLoaded {
                req_id,
                query,
                places: Ok(parsed),
            });
        }
        Err(e) => {
            deps.emit_if_current(AppEvent::MapPlacesLoaded {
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
    if target.msg_id.starts_with("local-") {
        deps.emit_if_current(AppEvent::SendFailed {
            conv_id,
            error: "Không thể trả lời tin nhắn chưa gửi xong.".to_string(),
        });
        return;
    }
    let client_id = gen_client_id();
    let clean_peer = clean_peer_id(&peer_id, is_group);
    let cli_id = if target.cli_msg_id.is_empty() {
        target.msg_id.clone()
    } else {
        target.cli_msg_id.clone()
    };
    let qmsg_owner = if target.is_self
        && (target.sender_id.trim().is_empty() || target.sender_id.trim() == "0")
    {
        session.uid.as_str()
    } else {
        target.sender_id.as_str()
    };
    let cli_type = map_msg_type_code(&target.msg_type);
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/quote?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "grid": clean_peer,
                "message": text,
                "clientId": client_id,
                "language": "vi",
                "qmsgOwner": qmsg_owner,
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
            format!("{domain}/api/message/quote?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "toid": clean_peer,
                "message": text,
                "clientId": client_id,
                "qmsgOwner": qmsg_owner,
                "qmsgId": target.msg_id,
                "qmsgCliId": cli_id,
                "qmsgType": cli_type,
                "qmsgTs": target.timestamp_ms,
                "qmsg": target.content,
                "imei": session.imei
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            if !deps.is_current_session() {
                return;
            }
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
                if deps.is_current_session() {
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
            }
            deps.log(format!("[MSG] Quote sent to {conv_id}"));
            deps.emit_if_current(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            deps.log(format!("[MSG] Quote failed: {error}"));
            deps.emit_if_current(AppEvent::SendFailed { conv_id, error });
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
    if msg_id.starts_with("local-") {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Không thể thả cảm xúc cho tin nhắn chưa gửi xong.".to_string(),
            is_error: true,
        });
        return;
    }
    let domain = session.domain_for("reaction", DEFAULT_REACTION_DOMAIN);
    let client_id = gen_client_id();
    let clean_peer = clean_peer_id(&peer_id, is_group);
    let c_msg_id: i64 = cli_msg_id
        .parse::<i64>()
        .or_else(|_| msg_id.parse::<i64>())
        .unwrap_or(client_id);
    let g_msg_id = msg_id.clone();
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
            format!("{domain}/api/group/reaction?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "react_list": [react_item],
                "grid": clean_peer,
                "imei": session.imei
            }),
        )
    } else {
        (
            format!("{domain}/api/message/reaction?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "react_list": [react_item],
                "toid": clean_peer,
                "imei": session.imei
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if !deps.is_current_session() {
                return;
            }
            let emoji = reaction_icon_to_emoji(&r_icon, r_type);
            if let Ok(st) = deps.storage.lock() {
                if deps.is_current_session() {
                    if let Some(updated) = st.append_message_reaction(&conv_id, &msg_id, emoji) {
                        deps.emit_if_current(AppEvent::MessageUpdated(updated));
                    }
                }
            }
            deps.log(format!("[REACT] Sent {emoji} to {msg_id}"));
        }
        Err(e) => {
            deps.log(format!("[REACT] Failed: {e}"));
            deps.emit_if_current(AppEvent::ToastNotice {
                message: format!("Thả cảm xúc thất bại: {e}"),
                is_error: true,
            });
        }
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
    if msg_id.starts_with("local-") {
        deps.emit_if_current(AppEvent::ToastNotice {
            message: "Không thể thu hồi tin nhắn chưa gửi xong.".to_string(),
            is_error: true,
        });
        return;
    }
    let client_id = gen_client_id();
    let clean_peer = clean_peer_id(&peer_id, is_group);
    let cli_undo = if cli_msg_id.is_empty() {
        client_id.to_string()
    } else {
        cli_msg_id
    };
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/undomsg?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "msgId": msg_id,
                "grid": clean_peer,
                "clientId": client_id,
                "visibility": 0,
                "cliMsgIdUndo": cli_undo,
                "imei": session.imei
            }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/undo?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "msgId": msg_id,
                "toid": clean_peer,
                "clientId": client_id,
                "cliMsgIdUndo": cli_undo
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(_) => {
            if !deps.is_current_session() {
                return;
            }
            if let Ok(st) = deps.storage.lock() {
                if deps.is_current_session() {
                    if let Some(updated) = st.mark_message_undone(&conv_id, &msg_id) {
                        st.reconcile_conversation_by_id(&conv_id);
                        deps.emit_if_current(AppEvent::MessageUpdated(updated));
                        if let Some(conv) = st.get_conversation(&conv_id) {
                            deps.emit_if_current(AppEvent::ConversationUpdated(conv));
                        }
                    }
                }
            }
            deps.log(format!("[UNDO] Recalled msg {msg_id}"));
        }
        Err(e) => {
            deps.log(format!("[UNDO] Failed: {e}"));
            deps.emit_if_current(AppEvent::SendFailed {
                conv_id,
                error: format!("Thu hồi lỗi: {e}"),
            });
        }
    }
}

async fn send_typing_req(
    http: &reqwest::Client,
    session: &SessionInfo,
    peer_id: &str,
    is_group: bool,
) -> Result<(), String> {
    let clean_peer = clean_peer_id(peer_id, is_group);
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/typing?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({ "grid": clean_peer, "imei": session.imei }),
        )
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        (
            format!("{domain}/api/message/typing?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({ "toid": clean_peer, "destType": 3, "imei": session.imei }),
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
    let clean_peer = clean_peer_id(peer_id, is_group);
    if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        let url = format!("{domain}/api/group/delivered?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());
        if let Ok(mid_num) = msg_id.parse::<i64>() {
            let payload = json!({
                "msg_ids": [mid_num],
                "grid": clean_peer,
                "seen": 1
            });
            let _ = post_form_encrypted(http, session, &url, &payload).await;
        }
    } else {
        let domain = session.domain_for("chat", DEFAULT_CHAT_DOMAIN);
        let url = format!("{domain}/api/message/seenv2?zpw_ver={API_VERSION}&zpw_type={}", session.api_type());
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
    let client_id = gen_client_id();
    let clean_peer = clean_peer_id(&peer_id, is_group);
    let (url, payload) = if is_group {
        let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
        (
            format!("{domain}/api/group/sticker?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "grid": clean_peer,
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
            format!("{domain}/api/message/sticker?zpw_ver={API_VERSION}&zpw_type={}", session.api_type()),
            json!({
                "toid": clean_peer,
                "stickerId": sticker_id,
                "cateId": cate_id,
                "type": stype,
                "clientId": client_id,
                "imei": session.imei,
                "zsource": 704
            }),
        )
    };

    match post_form_encrypted_checked(&deps.http, &session, &url, &payload).await {
        Ok(dec) => {
            if !deps.is_current_session() {
                return;
            }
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
                if deps.is_current_session() {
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
            }
            spawn_image_fetch(&deps, thumb_url, false);
            deps.log(format!("[STICKER] Sent id={sticker_id} to {conv_id}"));
            deps.emit_if_current(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            deps.log(format!("[STICKER] Send failed: {error}"));
            deps.emit_if_current(AppEvent::SendFailed { conv_id, error });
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

struct RecentNotifiedIds {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl RecentNotifiedIds {
    const MAX_LEN: usize = 2000;

    fn new() -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert_if_new(&mut self, key: String) -> bool {
        if !self.set.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > Self::MAX_LEN {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        true
    }
}

async fn ws_send_with_timeout(
    ws_stream: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    msg: Message,
) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(10), ws_stream.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("WS send timeout (10s)".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_loop(
    session: SessionInfo,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    async_files: Arc<AsyncFileWaiterHub>,
    session_epoch: Arc<AtomicU64>,
    captured_epoch: u64,
    pin_locked: Arc<AtomicBool>,
    mut cancel_rx: oneshot::Receiver<()>,
    mut repull_rx: mpsc::UnboundedReceiver<WsControlCmd>,
) {
    let is_current = || session_epoch.load(Ordering::Acquire) == captured_epoch;
    let emit = |ev: AppEvent| {
        if is_current() {
            let _ = event_tx.send(ev);
            (repaint)();
        }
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
    let mut notified_ids = RecentNotifiedIds::new();

    loop {
        if cancel_rx.try_recv().is_ok() || !is_current() {
            return;
        }

        let base_ws = &session.zpw_ws[attempt % session.zpw_ws.len()];
        let ws_url = build_ws_url_with_type(base_ws, now_ms(), session.api_type());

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

        let connect_res =
            tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(req))
                .await;
        match connect_res {
            Ok(Ok((mut ws_stream, resp_http))) => {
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
                let mut offline_dirty_convs = false;
                let mut last_rx = std::time::Instant::now();
                let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
                ping_interval.tick().await;

                loop {
                    if !is_current() {
                        let _ = ws_stream.close(None).await;
                        return;
                    }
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
                                    if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Binary(f.into())).await {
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
                            if last_rx.elapsed() > Duration::from_secs(75)
                                || (!authenticated && last_rx.elapsed() > Duration::from_secs(30))
                            {
                                emit_log(
                                    &event_tx,
                                    &repaint,
                                    format!(
                                        "[WS] Zombie socket detected (no rx for {}s, authed={authenticated}), reconnecting...",
                                        last_rx.elapsed().as_secs()
                                    ),
                                );
                                break;
                            }
                            if authenticated {
                                let ping_body = json!({ "eventId": now_ms() }).to_string();
                                let frame = ws_build_frame(
                                    1,
                                    ws_cmd::PING,
                                    ws_sub::KEEP_CONNECTION,
                                    Some(&ping_body),
                                );
                                if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Binary(frame.into())).await {
                                    emit_log(&event_tx, &repaint, format!("[WS] Ping send error: {e}"));
                                    break;
                                }
                            }
                        }
                        frame_opt = ws_stream.next() => {
                            let msg = match frame_opt {
                                Some(Ok(m)) => {
                                    last_rx = std::time::Instant::now();
                                    m
                                }
                                Some(Err(e)) => {
                                    emit_log(&event_tx, &repaint, format!("[WS] Read error: {e}"));
                                    break;
                                }
                                None => {
                                    emit_log(&event_tx, &repaint, "[WS] Stream closed by server");
                                    break;
                                }
                            };
                            if !is_current() {
                                let _ = ws_stream.close(None).await;
                                return;
                            }
                            match msg {
                                Message::Ping(p) => {
                                    if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Pong(p)).await {
                                        emit_log(&event_tx, &repaint, format!("[WS] Pong send error: {e}"));
                                        break;
                                    }
                                }
                                Message::Pong(_) => {
                                    // `last_rx` already refreshed above.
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
                                                let _ = ws_stream.close(None).await;
                                                return;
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
                                            if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Binary(f.into())).await {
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
                                            let cid = canonical_conv_id(&id_to, is_grp);
                                            if !cid.is_empty() {
                                                let lmid = root.get("lastMsgId").map(val_to_str).unwrap_or_default();
                                                seen_updates.push((cid.clone(), lmid));
                                                clear_ids.push(cid);
                                            }
                                        }
                                        for (cid, _, _, lmid) in parse_clear_unreads_entries(&inner) {
                                            seen_updates.push((cid.clone(), lmid));
                                            clear_ids.push(cid);
                                        }
                                        if !clear_ids.is_empty() && is_current() {
                                            if let Ok(mut st) = storage.lock() {
                                                if !is_current() {
                                                    return;
                                                }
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
                                        if !updates.is_empty() && is_current() {
                                            if let Ok(mut st) = storage.lock() {
                                                if !is_current() {
                                                    return;
                                                }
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
                                        || cmd == ws_cmd::CTRL_PULL_CTRL
                                        || cmd == ws_cmd::CTRL_PULL_VOIP;

                                    if is_ctrl {
                                        let meta = process_control_frame(
                                            &session,
                                            &data_field,
                                            &storage,
                                            &event_tx,
                                            &repaint,
                                            &internal_tx,
                                            &async_files,
                                            &session_epoch,
                                            captured_epoch,
                                        );
                                        if !NONE_IDS_QUEUES.contains(&cmd) && meta.persisted_ok && is_current() {
                                            if let Some(last_id) = &meta.last_action_id {
                                                if let Ok(st) = storage.lock() {
                                                    if is_current() {
                                                        record_queue_cursor_monotonic(
                                                            &st,
                                                            &format!("{cmd}_{sub_cmd}"),
                                                            last_id,
                                                            meta.is_reset_cursor,
                                                        );
                                                    }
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
                                                    if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Binary(f.into())).await {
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
                                            &session_epoch,
                                            captured_epoch,
                                            &pin_locked,
                                            &mut notified_ids,
                                        );

                                        if is_offline_chat {
                                            if meta.had_updates {
                                                offline_dirty_convs = true;
                                            }
                                            if !NONE_IDS_QUEUES.contains(&cmd) && meta.persisted_ok && is_current() {
                                                if let Some(last_id) = &meta.last_action_id {
                                                    if let Ok(st) = storage.lock() {
                                                        if is_current() {
                                                            record_queue_cursor_monotonic(
                                                                &st,
                                                                &format!("{cmd}_{sub_cmd}"),
                                                                last_id,
                                                                meta.is_reset_cursor,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            let mut sent_continuation = false;
                                            if meta.more {
                                                let pages = offline_pages_fetched.entry((cmd, sub_cmd)).or_insert(0);
                                                if *pages < 100 {
                                                    *pages += 1;
                                                    if let Some(last_id) = &meta.last_action_id {
                                                        let f = build_queue_continuation_frame(
                                                            &storage, cmd, sub_cmd, last_id,
                                                        );
                                                        if let Err(e) = ws_send_with_timeout(&mut ws_stream, Message::Binary(f.into())).await {
                                                            emit_log(&event_tx, &repaint, format!("[WS] Offline continuation send error: {e}"));
                                                            break;
                                                        }
                                                        sent_continuation = true;
                                                    }
                                                }
                                            }
                                            // Defer expensive full-table reconcile until offline queue burst finishes.
                                            if !sent_continuation {
                                                if offline_dirty_convs && is_current() {
                                                    if let Ok(mut st) = storage.lock() {
                                                        if is_current() {
                                                            st.reconcile_conversation_timestamps();
                                                            st.reconcile_unread_counts();
                                                            if let Ok(convs) = st.load_conversations() {
                                                                emit(AppEvent::ConversationsLoaded(convs));
                                                            }
                                                        }
                                                    }
                                                    offline_dirty_convs = false;
                                                }
                                                if !meta.more {
                                                    emit(AppEvent::SyncStatusChanged("Realtime + Đã đồng bộ".to_string()));
                                                }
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
            Ok(Err(e)) => {
                emit_log(&event_tx, &repaint, format!("[WS] Connect failed: {e}"));
            }
            Err(_) => {
                emit_log(&event_tx, &repaint, "[WS] Connect timed out (15s)");
            }
        }

        if authen_rejects >= 3 || !is_current() {
            return;
        }
        let wait_s = backoffs[attempt.min(backoffs.len() - 1)];
        attempt += 1;
        emit(AppEvent::WsStatusChanged(WsStatus::Error(format!(
            "Mất kết nối, thử lại sau {wait_s}s..."
        ))));
        tokio::select! {
            _ = &mut cancel_rx => return,
            _ = tokio::time::sleep(Duration::from_secs(wait_s)) => {}
        }
    }
}

struct PushMeta {
    last_action_id: Option<String>,
    is_reset_cursor: bool,
    more: bool,
    persisted_ok: bool,
    had_updates: bool,
}

fn is_valid_action_id(raw: &str) -> bool {
    let t = raw.trim();
    !t.is_empty() && t != "0" && t != "-1"
}

fn should_advance_queue_cursor(current: Option<&str>, candidate: &str, is_reset: bool) -> bool {
    let cand = candidate.trim();
    if !is_valid_action_id(cand) {
        return false;
    }
    if is_reset {
        return true;
    }
    match current.map(str::trim) {
        None => true,
        Some(cur) if !is_valid_action_id(cur) => true,
        Some(cur) => compare_zalo_msg_id(cand, cur) == std::cmp::Ordering::Greater,
    }
}

fn record_queue_cursor_monotonic(
    st: &Storage,
    queue_key: &str,
    candidate: &str,
    is_reset: bool,
) {
    let cur = st.get_queue_last_id(queue_key);
    if should_advance_queue_cursor(cur.as_deref(), candidate, is_reset) {
        let _ = st.record_queue_cursor(queue_key, candidate.trim());
    }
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
        .map(|s| s.trim().to_string())
        .filter(|s| is_valid_action_id(s));
    let (last_action_id, is_reset_cursor) = if let Some(rid) = reset_id {
        (Some(rid), true)
    } else {
        let lid = payload_root
            .get("lastActionId")
            .map(val_to_str)
            .map(|s| s.trim().to_string())
            .filter(|s| is_valid_action_id(s));
        (lid, false)
    };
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
        is_reset_cursor,
        more,
        persisted_ok: true,
        had_updates: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn process_control_frame(
    session: &SessionInfo,
    outer: &Value,
    storage: &Arc<Mutex<Storage>>,
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    async_files: &Arc<AsyncFileWaiterHub>,
    session_epoch: &Arc<AtomicU64>,
    captured_epoch: u64,
) -> PushMeta {
    let is_current = || session_epoch.load(Ordering::Acquire) == captured_epoch;
    if !is_current() {
        return PushMeta {
            last_action_id: None,
            is_reset_cursor: false,
            more: false,
            persisted_ok: false,
            had_updates: false,
        };
    }
    let inner = decode_inner_envelope(session, outer);
    let root = inner.get("data").unwrap_or(&inner);

    if root.get("act_type").and_then(|v| v.as_str()) == Some("voip") && root.get("controls").is_none() {
        let _ = internal_tx.send(InternalMsg::VoipControlReceived {
            ctrl: root.clone(),
            epoch: captured_epoch,
        });
    }

    let clear_entries = parse_clear_unreads_entries(root);
    if !clear_entries.is_empty() && is_current() {
        if let Ok(mut st) = storage.lock() {
            if is_current() {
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
                let from_canon = canonical_conv_id(&from_uid, false);
                let self_canon = canonical_conv_id(&session.uid, false);
                let conv_id = if is_group {
                    canonical_conv_id(&to_uid, true)
                } else if from_canon == self_canon || from_uid == "0" {
                    canonical_conv_id(&to_uid, false)
                } else {
                    from_canon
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
                        if !mid.is_empty() && is_current() {
                            if let Ok(st) = storage.lock() {
                                if is_current() {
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
    }

    let mut need_refresh_pins_unreads = false;
    let mut refresh_active_pinned = false;
    let mut pinned_refresh_targets: Vec<(String, String, bool)> = Vec::new();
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

            if act_type == "voip" {
                let mut ctrl_obj = match content_val.clone() {
                    Value::Object(m) => m,
                    _ => serde_json::Map::new(),
                };
                ctrl_obj
                    .entry("act".to_string())
                    .or_insert_with(|| Value::String(act.to_string()));
                ctrl_obj
                    .entry("act_type".to_string())
                    .or_insert_with(|| Value::String("voip".to_string()));
                if !data_obj.is_null() {
                    ctrl_obj.insert("data".to_string(), data_obj.clone());
                }
                let _ = internal_tx.send(InternalMsg::VoipControlReceived {
                    ctrl: Value::Object(ctrl_obj),
                    epoch: captured_epoch,
                });
                continue;
            }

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
            if matches!(
                act,
                "new_pin_topic"
                    | "update_pin_topic"
                    | "unpin_topic"
                    | "reorder_pin_topic"
                    | "update_topic"
                    | "remove_topic"
                    | "update_board"
                    | "remove_board"
            ) {
                let raw_gid = data_obj
                    .get("groupId")
                    .or_else(|| data_obj.get("grid"))
                    .or_else(|| content_val.get("groupId"))
                    .or_else(|| c.get("toUid"))
                    .or_else(|| c.get("idTo"))
                    .map(val_to_str)
                    .unwrap_or_default();
                let clean_gid = raw_gid.trim().trim_start_matches('g').trim().to_string();
                if !clean_gid.is_empty() && clean_gid != "0" {
                    pinned_refresh_targets.push((
                        canonical_conv_id(&clean_gid, true),
                        clean_gid,
                        true,
                    ));
                } else {
                    refresh_active_pinned = true;
                }
                continue;
            }
            if matches!(
                act,
                "pin_create" | "pin_unpin" | "pin_reorder" | "pin_force_sync"
            ) {
                let direct_cid = data_obj
                    .get("conversationId")
                    .or_else(|| content_val.get("conversationId"))
                    .map(val_to_str)
                    .unwrap_or_default();
                let fallback_peer = if !direct_cid.trim().is_empty() && direct_cid.trim() != "0" {
                    direct_cid
                } else {
                    let to_uid = c
                        .get("toUid")
                        .or_else(|| c.get("idTo"))
                        .or_else(|| data_obj.get("toUid"))
                        .map(val_to_str)
                        .unwrap_or_default();
                    let from_uid = c
                        .get("fromUid")
                        .or_else(|| c.get("uidFrom"))
                        .or_else(|| data_obj.get("fromUid"))
                        .map(val_to_str)
                        .unwrap_or_default();
                    let from_clean = from_uid.trim().trim_start_matches('u');
                    let self_clean = session.uid.trim().trim_start_matches('u');
                    if from_clean.is_empty() || from_clean == "0" || from_clean == self_clean {
                        to_uid
                    } else {
                        from_uid
                    }
                };
                let is_grp = fallback_peer.trim().starts_with('g');
                let clean = fallback_peer.trim().trim_start_matches(['g', 'u']).trim().to_string();
                if !clean.is_empty() && clean != "0" {
                    pinned_refresh_targets.push((
                        canonical_conv_id(&clean, is_grp),
                        clean,
                        is_grp,
                    ));
                } else {
                    refresh_active_pinned = true;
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
            let from_canon = canonical_conv_id(&from_uid, false);
            let self_canon = canonical_conv_id(&session.uid, false);
            let conv_id = if is_group {
                canonical_conv_id(&to_uid, true)
            } else if from_canon == self_canon || from_uid == "0" || from_uid.is_empty() {
                canonical_conv_id(&to_uid, false)
            } else {
                from_canon
            };
            let mid = data_obj
                .get("msgId")
                .or_else(|| data_obj.get("globalMsgId"))
                .or_else(|| data_obj.get("cliMsgId"))
                .or_else(|| c.get("msgId"))
                .map(val_to_str)
                .unwrap_or_default();
            if !conv_id.is_empty() && !mid.is_empty() && is_current() {
                if let Ok(st) = storage.lock() {
                    if is_current() {
                        let updated_opt = if is_undo {
                            st.mark_message_undone(&conv_id, &mid)
                        } else {
                            st.mark_message_deleted(&conv_id, &mid)
                        };
                        if let Some(updated) = updated_opt {
                            st.reconcile_conversation_by_id(&conv_id);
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
    if !pinned_refresh_targets.is_empty() {
        let mut seen = HashSet::new();
        for (conv_id, peer_id, is_group) in pinned_refresh_targets {
            if seen.insert(conv_id.clone()) {
                let _ = internal_tx.send(InternalMsg::RefreshPinnedMessages {
                    conv_id,
                    peer_id,
                    is_group,
                });
            }
        }
    } else if refresh_active_pinned {
        let _ = internal_tx.send(InternalMsg::RefreshActivePinnedMessages);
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
    session_epoch: &Arc<AtomicU64>,
    captured_epoch: u64,
    pin_locked: &Arc<AtomicBool>,
    notified_ids: &mut RecentNotifiedIds,
) -> PushMeta {
    let is_current = || session_epoch.load(Ordering::Acquire) == captured_epoch;
    if !is_current() {
        return PushMeta {
            last_action_id: None,
            is_reset_cursor: false,
            more: false,
            persisted_ok: false,
            had_updates: false,
        };
    }

    let inner_data = decode_inner_envelope(session, outer);
    let payload_root = inner_data.get("data").unwrap_or(&inner_data);
    let mut meta = extract_last_action_and_more(payload_root);

    let seen_updates = extract_status_seen_updates(payload_root, false, &session.uid);
    let (mut extracted, sticker_refs) =
        extract_messages_from_envelope_with_meta(&inner_data, &session.uid, cmd == ws_cmd::PUSH_MSG_GROUP);
    if !extracted.is_empty() {
        emit_log(
            event_tx,
            repaint,
            format!(
                "[WS] cmd={cmd} received {} messages (more={})",
                extracted.len(),
                meta.more
            ),
        );
    }

    let mut unknown_uids = Vec::new();
    let mut unknown_gids = Vec::new();
    let now = now_ms();
    let had_extracted = !extracted.is_empty();
    meta.had_updates = had_extracted || !seen_updates.is_empty();

    let mut notifications: Vec<(String, bool, String, String)> = Vec::new();

    if meta.had_updates {
        match storage.lock() {
            Ok(mut st) => {
                if !is_current() {
                    meta.persisted_ok = false;
                    return meta;
                }
                for (cid, lmid) in &seen_updates {
                    st.update_last_seen_msg_id(cid, lmid);
                }

                // Resolve missing sender names & identify genuinely NEW notification candidates before batch insert.
                let mut is_newly_inserted: Vec<bool> = vec![false; extracted.len()];
                for (i, msg) in extracted.iter_mut().enumerate() {
                    if !msg.is_self && msg.sender_name.is_empty() && !msg.sender_id.is_empty() {
                        if let Some(name) = st.get_user_name(&msg.sender_id) {
                            msg.sender_name = name;
                        }
                    }
                    let notify_window = !msg.is_self
                        && (!is_offline_batch || (now - msg.timestamp_ms).abs() < 120_000);
                    if notify_window {
                        is_newly_inserted[i] =
                            st.get_message(&msg.conv_id, &msg.msg_id).is_none();
                    }
                }

                if had_extracted {
                    if let Err(e) = st.insert_messages_batch(&extracted) {
                        meta.persisted_ok = false;
                        emit_log(
                            event_tx,
                            repaint,
                            format!("[WS] cmd={cmd} DB batch insert failed (cursor held): {e}"),
                        );
                    } else {
                        // Collapse per-conv preview updates to 1 UPDATE per touched conversation in this frame.
                        struct ConvPreviewAgg {
                            peer_id: String,
                            display_sender: String,
                            is_group: bool,
                            preview_text: String,
                            last_ts: i64,
                            unread_delta: i32,
                        }
                        let mut conv_aggs: HashMap<String, ConvPreviewAgg> = HashMap::new();
                        for (i, msg) in extracted.iter().enumerate() {
                            let is_group = msg.conv_id.starts_with('g');
                            let peer_id = msg.conv_id.trim_start_matches('g').to_string();
                            let display_sender = if !is_group && !msg.is_self && !msg.sender_name.is_empty() {
                                msg.sender_name.clone()
                            } else {
                                peer_id.clone()
                            };
                            let preview_text = if msg.msg_type == "chat.recommended" {
                                format_link_sidebar_preview(&msg.content, &msg.file_url)
                            } else {
                                msg.content.clone()
                            };
                            let delta = if msg.is_self || is_offline_batch { 0 } else { 1 };
                            conv_aggs
                                .entry(msg.conv_id.clone())
                                .and_modify(|agg| {
                                    agg.unread_delta += delta;
                                    if msg.timestamp_ms >= agg.last_ts {
                                        agg.last_ts = msg.timestamp_ms;
                                        agg.preview_text = preview_text.clone();
                                        if agg.display_sender == agg.peer_id && display_sender != peer_id {
                                            agg.display_sender = display_sender.clone();
                                        }
                                    }
                                })
                                .or_insert(ConvPreviewAgg {
                                    peer_id: peer_id.clone(),
                                    display_sender,
                                    is_group,
                                    preview_text: preview_text.clone(),
                                    last_ts: msg.timestamp_ms,
                                    unread_delta: delta,
                                });

                            if !msg.is_self && msg.sender_name.is_empty() && !msg.sender_id.is_empty() {
                                unknown_uids.push(msg.sender_id.clone());
                            }
                            if is_newly_inserted[i] {
                                let dedup_key = format!("{}:{}", msg.conv_id, msg.msg_id);
                                if notified_ids.insert_if_new(dedup_key) {
                                    let mut notify_title = if !msg.sender_name.is_empty() {
                                        msg.sender_name.clone()
                                    } else {
                                        "LVZ".to_string()
                                    };
                                    if let Some(conv) = st.get_conversation(&msg.conv_id) {
                                        if !conv.name.is_empty() && conv.name != conv.peer_id {
                                            notify_title = if is_group && !msg.sender_name.is_empty() {
                                                format!("{} — {}", conv.name, msg.sender_name)
                                            } else {
                                                conv.name.clone()
                                            };
                                        }
                                    }
                                    notifications.push((
                                        msg.conv_id.clone(),
                                        is_group,
                                        notify_title,
                                        preview_text,
                                    ));
                                }
                            }
                        }

                        for (cid, agg) in conv_aggs {
                            let _ = st.update_conversation_preview(
                                &cid,
                                &agg.peer_id,
                                &agg.display_sender,
                                agg.is_group,
                                &agg.preview_text,
                                agg.last_ts,
                                agg.unread_delta,
                            );
                            if let Some(conv) = st.get_conversation(&cid) {
                                if agg.is_group
                                    && (conv.name.is_empty()
                                        || conv.name == conv.peer_id
                                        || conv.name == conv.id)
                                {
                                    unknown_gids.push(conv.peer_id);
                                } else if !agg.is_group
                                    && (conv.name.is_empty()
                                        || conv.name == conv.peer_id
                                        || conv.name == conv.id)
                                {
                                    unknown_uids.push(conv.peer_id);
                                }
                            }
                        }
                    }
                }

                if !is_offline_batch && is_current() {
                    st.reconcile_unread_counts();
                    if let Ok(convs) = st.load_conversations() {
                        let _ = event_tx.send(AppEvent::ConversationsLoaded(convs));
                    }
                }
            }
            Err(_) => {
                meta.persisted_ok = false;
            }
        }
    }

    if is_current() {
        let locked_now = pin_locked.load(Ordering::Acquire);
        for (conv_id, is_group, title, body) in notifications {
            let (title, body) = redact_notify_user_if_locked(locked_now, title, body);
            let category = if is_group {
                NotificationCategory::GroupMessage
            } else {
                NotificationCategory::DirectMessage
            };
            let _ = event_tx.send(AppEvent::NotifyUser {
                conv_id,
                category,
                title,
                body,
            });
        }
        if meta.persisted_ok {
            for msg in extracted {
                let _ = event_tx.send(AppEvent::IncomingMessage(msg));
            }
        }
        if meta.had_updates {
            (repaint)();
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

    meta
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

    let quote_preview = parse_ws_quote_preview(item.get("quote"));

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

fn is_photo_msg_type(msg_type: &str) -> bool {
    let mt = msg_type.trim().to_ascii_lowercase();
    matches!(mt.as_str(), "chat.photo" | "chat.doodle" | "chat.gif" | "photo")
        || mt.starts_with("chat.photo.")
}

fn extract_quote_text_from_val(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    return extract_quote_text_from_val(&parsed);
                }
            }
            Some(trimmed.to_string())
        }
        Value::Object(_) => {
            let nested_params = parse_nested_params(v);
            for layer in [Some(v), nested_params.as_ref()].into_iter().flatten() {
                for key in [
                    "title",
                    "msg",
                    "text",
                    "description",
                    "desc",
                    "fileName",
                    "file_name",
                    "href",
                ] {
                    if let Some(s) = layer.get(key).and_then(|x| x.as_str()) {
                        let t = s.trim();
                        if !t.is_empty() && !t.starts_with('{') {
                            return Some(t.to_string());
                        }
                    }
                }
            }
            let has_img = [Some(v), nested_params.as_ref()]
                .into_iter()
                .flatten()
                .any(|layer| {
                    ["thumb", "thumbUrl", "hdThumb", "normalUrl", "oriUrl"]
                        .iter()
                        .any(|k| {
                            layer
                                .get(*k)
                                .and_then(|x| x.as_str())
                                .is_some_and(|s| !s.trim().is_empty())
                        })
                });
            if has_img {
                Some("[Hình ảnh]".to_string())
            } else {
                Some("[Đính kèm]".to_string())
            }
        }
        _ => None,
    }
}

fn parse_ws_quote_preview(raw_quote: Option<&Value>) -> String {
    let Some(q) = parse_nested_json_opt(raw_quote) else {
        return String::new();
    };
    let qowner = q
        .get("fromD")
        .or_else(|| q.get("ownerName"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Trả lời");
    let body = q
        .get("msg")
        .and_then(extract_quote_text_from_val)
        .or_else(|| {
            parse_nested_json_opt(q.get("attach"))
                .and_then(|att| extract_quote_text_from_val(&att))
                .or_else(|| {
                    q.get("attach")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|_| "[Đính kèm]".to_string())
                })
        })
        .unwrap_or_default();
    if body.is_empty() {
        String::new()
    } else {
        format!("{qowner}: {body}")
    }
}

fn first_valid_url_in(layers: &[Option<&Value>], keys: &[&str]) -> String {
    for layer in layers.iter().flatten() {
        for &k in keys {
            if let Some(raw) = layer.get(k).and_then(|v| v.as_str()) {
                if let Some(clean) = normalize_media_url(raw) {
                    return clean;
                }
            }
        }
    }
    String::new()
}

fn first_valid_url(obj: &Value, keys: &[&str]) -> String {
    first_valid_url_in(&[Some(obj)], keys)
}

fn first_valid_image_url_in(
    layers: &[Option<&Value>],
    keys: &[&str],
    exclude_href: &str,
) -> String {
    for layer in layers.iter().flatten() {
        for &k in keys {
            if let Some(raw) = layer.get(k).and_then(|v| v.as_str()) {
                if let Some(clean) = normalize_media_url(raw) {
                    if !is_jxl_url(&clean) && is_valid_image_url(&clean, exclude_href) {
                        return clean;
                    }
                }
            }
        }
    }
    for layer in layers.iter().flatten() {
        for &k in keys {
            if let Some(raw) = layer.get(k).and_then(|v| v.as_str()) {
                if let Some(clean) = normalize_media_url(raw) {
                    if is_valid_image_url(&clean, exclude_href) {
                        return clean;
                    }
                }
            }
        }
    }
    String::new()
}

fn first_valid_image_url(obj: &Value, keys: &[&str], exclude_href: &str) -> String {
    first_valid_image_url_in(&[Some(obj)], keys, exclude_href)
}

fn parse_nested_json_opt(v: Option<&Value>) -> Option<Value> {
    match v {
        Some(Value::Object(_)) => v.cloned(),
        Some(Value::String(s)) => serde_json::from_str::<Value>(s.trim()).ok(),
        _ => None,
    }
}

fn extract_lat_lon_from_layer(v: &Value) -> Option<(f64, f64)> {
    let lat = v
        .get("lat")
        .or_else(|| v.get("latitude"))
        .and_then(val_to_f64)?;
    let lon = v
        .get("lo")
        .or_else(|| v.get("lon"))
        .or_else(|| v.get("lng"))
        .or_else(|| v.get("longitude"))
        .and_then(val_to_f64)?;
    if crate::map_view::is_valid_lat_lon(lat, lon) {
        Some((lat, lon))
    } else {
        None
    }
}

fn extract_location_lat_lon(obj: &Value, params_val: Option<&Value>) -> Option<(f64, f64)> {
    if let Some(pair) = extract_lat_lon_from_layer(obj) {
        return Some(pair);
    }
    for key in ["location", "geo", "coord", "coords", "coordinate"] {
        if let Some(sub) = parse_nested_json_opt(obj.get(key)) {
            if let Some(pair) = extract_lat_lon_from_layer(&sub) {
                return Some(pair);
            }
        }
    }
    if let Some(p) = params_val {
        if let Some(pair) = extract_lat_lon_from_layer(p) {
            return Some(pair);
        }
        for key in ["location", "geo", "coord", "coords", "coordinate"] {
            if let Some(sub) = parse_nested_json_opt(p.get(key)) {
                if let Some(pair) = extract_lat_lon_from_layer(&sub) {
                    return Some(pair);
                }
            }
        }
    }
    None
}

fn extract_file_message_name(obj: &Value, params_val: Option<&Value>) -> Option<String> {
    let mut first_any: Option<String> = None;
    for layer in [Some(obj), params_val].into_iter().flatten() {
        for key in ["fileName", "file_name", "title", "name", "description"] {
            if let Some(s) = layer.get(key).and_then(|v| v.as_str()) {
                let clean = s.trim();
                if clean.is_empty() || is_generic_file_placeholder(clean) {
                    continue;
                }
                if has_filename_extension(clean) {
                    return Some(clean.to_string());
                }
                if first_any.is_none() {
                    first_any = Some(clean.to_string());
                }
            }
        }
    }
    if let Some(base) = first_any {
        for layer in [Some(obj), params_val].into_iter().flatten() {
            for ext_key in ["extension", "fileExt", "file_ext"] {
                if let Some(ext) = layer.get(ext_key).and_then(|v| v.as_str()) {
                    let clean_ext = ext.trim().trim_start_matches('.');
                    if !clean_ext.is_empty()
                        && clean_ext.len() <= 16
                        && clean_ext.chars().all(|c| c.is_ascii_alphanumeric())
                    {
                        return Some(format!("{base}.{clean_ext}"));
                    }
                }
            }
        }
        return Some(base);
    }
    None
}

fn parse_nested_params(obj: &Value) -> Option<Value> {
    parse_nested_json_opt(obj.get("params"))
}

fn parse_rich_content(
    raw_content: Option<&Value>,
    msg_type: &str,
) -> (String, String, String, Option<i64>) {
    if msg_type == "webchat" {
        if let Some(Value::String(s)) = raw_content {
            return (s.clone(), String::new(), String::new(), None);
        }
    }

    let parsed_obj: Option<Value> = match raw_content {
        Some(Value::Object(_)) => raw_content.cloned(),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => Some(v),
                    Err(_) => return (s.clone(), String::new(), String::new(), None),
                }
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

    let layers = [Some(&obj), params_val.as_ref()];
    let mut file_url = if matches!(msg_type, "share.file" | "chat.file") {
        first_valid_url_in(
            &layers,
            &[
                "hdUrl",
                "oriUrl",
                "href",
                "fileUrl",
                "file_url",
                "url",
                "normalUrl",
                "thumb",
                "thumbUrl",
            ],
        )
    } else {
        first_valid_url_in(
            &layers,
            &["hdUrl", "oriUrl", "href", "normalUrl", "thumb", "thumbUrl"],
        )
    };
    let thumb_url = if is_photo_msg_type(msg_type) {
        first_valid_image_url_in(
            &layers,
            &["thumb", "thumbUrl", "hdThumb", "normalUrl", "oriUrl", "href"],
            "",
        )
    } else {
        match msg_type {
            "chat.video.msg" | "chat.video.live.msg" => {
                first_valid_image_url_in(&layers, &["thumb", "thumbUrl", "hdThumb"], &file_url)
            }
            "chat.voice" | "chat.location.new" => String::new(),
            "share.file" | "chat.file" => {
                first_valid_image_url_in(&layers, &["thumb", "thumbUrl"], &file_url)
            }
            "chat.recommended" => {
                first_valid_image_url_in(&layers, &["thumb", "thumbUrl", "hdThumb"], &file_url)
            }
            _ => first_valid_image_url_in(&layers, &["thumb", "thumbUrl", "hdThumb"], &file_url),
        }
    };
    if file_url.is_empty() && !thumb_url.is_empty() {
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
        "share.file" | "chat.file" => {
            let fname_opt = extract_file_message_name(&obj, params_val.as_ref());
            let fsize = [Some(&obj), params_val.as_ref()]
                .into_iter()
                .flatten()
                .find_map(|layer| {
                    layer
                        .get("fileSize")
                        .or_else(|| layer.get("totalSize"))
                        .or_else(|| layer.get("size"))
                        .or_else(|| layer.get("file_size"))
                        .and_then(val_to_i64)
                        .filter(|&v| v > 0)
                })
                .map(|v| format_file_size(v as u64))
                .unwrap_or_default();
            match (fname_opt.as_deref(), fsize.is_empty()) {
                (Some(t), false) => format!("[File] {t} ({fsize})"),
                (Some(t), true) => format!("[File] {t}"),
                (None, false) => format!("[File đính kèm] ({fsize})"),
                (None, true) => "[File đính kèm]".to_string(),
            }
        }
        "chat.location.new" => {
            if let Some((la, lo)) = extract_location_lat_lon(&obj, params_val.as_ref()) {
                file_url = format!("https://maps.google.com/?q={la},{lo}");
            } else if let Some(coords) =
                crate::map_view::extract_map_coords(msg_type, title.unwrap_or(""), &file_url)
            {
                file_url = format!("https://maps.google.com/?q={},{}", coords.lat, coords.lon);
            }
            match title {
                Some(t) => format!("[Vị trí] {t}"),
                None => "[Vị trí]".to_string(),
            }
        }
        "chat.recommended" => {
            let action = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
            if action.contains("call") {
                format_call_recommended_text(&obj, params_val.as_ref(), title)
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

pub(crate) fn format_call_recommended_text(
    obj: &Value,
    params_val: Option<&Value>,
    title: Option<&str>,
) -> String {
    let action = obj.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let desc = obj
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let raw_dur = obj
        .get("duration")
        .or_else(|| params_val.and_then(|p| p.get("duration")))
        .and_then(val_to_i64)
        .unwrap_or(0);
    let secs = if raw_dur > 86_400 {
        (raw_dur + 500) / 1000
    } else {
        raw_dur
    };
    let dur_str = if secs > 0 {
        format_duration_ms(secs * 1000)
    } else {
        String::new()
    };

    let call_type = params_val
        .and_then(|p| p.get("callType").or_else(|| p.get("type")))
        .and_then(val_to_i64)
        .unwrap_or(0);
    let is_video_param = params_val
        .and_then(|p| p.get("isVideo"))
        .map(|v| v == &Value::Bool(true) || val_to_i64(v).unwrap_or(0) == 1)
        .unwrap_or(false);
    let title_l = title.unwrap_or("").to_ascii_lowercase();
    let desc_l = desc.to_ascii_lowercase();
    let action_l = action.to_ascii_lowercase();
    let is_video = is_video_param
        || matches!(call_type, 3 | 6)
        || action_l.contains("video")
        || title_l.contains("video")
        || desc_l.contains("video");

    let is_miss = action_l.contains("miss");
    let base = if is_miss {
        if is_video {
            "Cuộc gọi video nhỡ"
        } else {
            "Cuộc gọi nhỡ"
        }
    } else if action_l.contains("receive") {
        if is_video {
            "Cuộc gọi video đến"
        } else {
            "Cuộc gọi đến"
        }
    } else if action_l.contains("calling") {
        if is_video {
            "Cuộc gọi video đi"
        } else {
            "Cuộc gọi đi"
        }
    } else if is_video {
        "Cuộc gọi video"
    } else {
        "Cuộc gọi"
    };

    if !is_miss && !dur_str.is_empty() {
        format!("[{base} • {dur_str}]")
    } else {
        format!("[{base}]")
    }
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
        "https://zwid.api.zalo.me/api/znoise?zpw_ver={API_VERSION}&zpw_type={}",
        session.api_type()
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
    cancelled: &AtomicBool,
) -> Result<ZNoiseMap, String> {
    const MAX_ZNOISE_REQUESTS: usize = 128;

    let mut all_mapped = ZNoiseMap::default();
    let mut queue: VecDeque<(Vec<u64>, Vec<u64>, bool)> = VecDeque::new();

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
            queue.push_back((uid_slice, gid_slice, false));
        }
    }

    let mut successes = 0usize;
    let mut requests_made = 0usize;
    let mut consecutive_failures = 0usize;
    let mut skipped_singletons = 0usize;
    let mut last_err = String::new();

    while let Some((uids, gids, retried_once)) = queue.pop_front() {
        if cancelled.load(Ordering::Acquire) {
            return Err("Đã hủy đồng bộ từ điện thoại.".to_string());
        }
        if uids.is_empty() && gids.is_empty() {
            continue;
        }
        if requests_made >= MAX_ZNOISE_REQUESTS {
            if successes == 0 {
                return Err(if last_err.is_empty() {
                    "Vượt giới hạn yêu cầu ánh xạ /api/znoise.".to_string()
                } else {
                    last_err
                });
            }
            break;
        }
        requests_made += 1;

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
                if !retried_once && requests_made < MAX_ZNOISE_REQUESTS {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    queue.push_front((uids, gids, true));
                    continue;
                }
                if !uids.is_empty() && !gids.is_empty() {
                    queue.push_front((Vec::new(), gids, false));
                    queue.push_front((uids, Vec::new(), false));
                } else if uids.len() > 1 {
                    let mid = uids.len() / 2;
                    queue.push_front((uids[mid..].to_vec(), Vec::new(), false));
                    queue.push_front((uids[..mid].to_vec(), Vec::new(), false));
                } else if gids.len() > 1 {
                    let mid = gids.len() / 2;
                    queue.push_front((Vec::new(), gids[mid..].to_vec(), false));
                    queue.push_front((Vec::new(), gids[..mid].to_vec(), false));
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

    ctx.cancel_active_mobile_sync_flag();
    ctx.mobile_sync = Some(ActiveMobileSync {
        keypair: keypair.clone(),
        pc_name: pc_name.clone(),
        cancelled: Arc::new(AtomicBool::new(false)),
        started: false,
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
            ("zpw_type", session.api_type().to_string()),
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
                ("zpw_type", session.api_type().to_string()),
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
                ("zpw_type", session.api_type().to_string()),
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

#[allow(clippy::too_many_arguments)]
async fn download_backup_bytes(
    initial_url: &url::Url,
    expected_md5: Option<&str>,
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
        if cancelled.load(Ordering::Acquire) {
            return Err("Đã hủy đồng bộ từ điện thoại.".to_string());
        }
        let mut current_url = initial_url.clone();
        let mut hops = 0usize;

        let outcome = loop {
            if cancelled.load(Ordering::Acquire) {
                break BackupAttemptOutcome::Fatal("Đã hủy đồng bộ từ điện thoại.".to_string());
            }
            let attach_cookie = is_allowed_zalo_cookie_url(current_url.as_str());
            let mut req = if !attach_cookie {
                let validated_addrs = match validate_public_url_dns(&current_url).await {
                    Ok(addrs) => addrs,
                    Err(e) => {
                        break BackupAttemptOutcome::Fatal(format!(
                            "Từ chối tải sao lưu từ địa chỉ không an toàn: {}",
                            e.into_string()
                        ));
                    }
                };
                let pin_domain = match current_url.host() {
                    Some(url::Host::Domain(domain)) if !validated_addrs.is_empty() => {
                        Some((domain, validated_addrs.as_slice()))
                    }
                    _ => None,
                };
                build_backup_public_hop_client(pin_domain).get(current_url.clone())
            } else {
                backup_http.get(current_url.clone())
            };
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
                match read_response_bounded(resp, MAX_BACKUP_DOWNLOAD_BYTES, Some(cancelled)).await {
                    Ok(bytes) => {
                        if let Some(exp) = expected_md5 {
                            let actual = format!("{:x}", Md5::digest(&bytes));
                            if actual != exp {
                                emit_log(
                                    event_tx,
                                    repaint,
                                    format!(
                                        "[MOBILE-SYNC] Backup MD5 mismatch on attempt {attempt}/{max_attempts} (expected={exp}, actual={actual})"
                                    ),
                                );
                                break BackupAttemptOutcome::RetryNet(format!(
                                    "Tệp sao lưu bị lỗi kiểm tra MD5 (expected={exp}, actual={actual})"
                                ));
                            }
                            emit_log(event_tx, repaint, "[MOBILE-SYNC] Backup MD5 checksum verified");
                        }
                        emit_log(
                            event_tx,
                            repaint,
                            format!(
                                "[MOBILE-SYNC] Backup download OK on attempt {attempt}/{max_attempts} ({}, hops={hops}, bytes={})",
                                safe_url_diag(&current_url),
                                bytes.len()
                            ),
                        );
                        break BackupAttemptOutcome::Bytes(bytes);
                    }
                    Err(e) => {
                        if cancelled.load(Ordering::Acquire) || e.contains("exceeds") {
                            break BackupAttemptOutcome::Fatal(e);
                        }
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
    ctx: &mut WorkerCtx,
    session: &SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
    info: SyncMsgInfo,
) {
    let Some(active) = ctx.mobile_sync.as_mut() else {
        return;
    };
    if active.keypair.public_key_spki_b64 != info.public_key {
        ctx.log("[MOBILE-SYNC] Ignoring syncmsg_info with mismatched public_key");
        return;
    }
    if active.started {
        ctx.log("[MOBILE-SYNC] Ignoring duplicate syncmsg_info while import is already running");
        return;
    }
    active.started = true;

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
    let session_epoch = ctx.session_epoch.clone();
    let captured_epoch = ctx.current_epoch();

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
        let is_aborted = || {
            cancelled.load(Ordering::Acquire)
                || session_epoch.load(Ordering::Acquire) != captured_epoch
        };

        let finish_err = |msg: String| {
            emit_log(&event_tx, &repaint, format!("[MOBILE-SYNC] Error: {msg}"));
            if session_epoch.load(Ordering::Acquire) == captured_epoch {
                let _ = event_tx.send(AppEvent::MobileSyncProgress {
                    active: false,
                    message: msg,
                });
                (repaint)();
            }
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
        };

        if is_aborted() {
            return;
        }
        if info.url.is_empty() {
            delete_snapshot_mobile_msg(&http, &sess, &info.public_key).await;
            return finish_err("Điện thoại không trả về URL tải bản sao lưu.".to_string());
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

        let expected_md5_owned = info.checksum.trim().to_ascii_lowercase();
        let expected_md5 = if expected_md5_owned.len() == 32
            && expected_md5_owned.bytes().all(|b| b.is_ascii_hexdigit())
        {
            Some(expected_md5_owned.as_str())
        } else {
            None
        };

        let enc_bytes = match download_backup_bytes(
            &parsed_url,
            expected_md5,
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
        if is_aborted() {
            emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted after download");
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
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
        if is_aborted() {
            emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted before extract");
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
        }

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
        if is_aborted() {
            emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted after extract");
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
        }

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
            return finish_err("Không có tin nhắn hợp lệ trong gói sao lưu.".to_string());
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

        let mut noise_map =
            match fetch_znoise_map(&http, &sess, &plain_uids, &plain_gids, &cancelled).await {
                Ok(m) => m,
                Err(e) => return finish_err(format!("Ánh xạ /api/znoise thất bại: {e}")),
            };
        if is_aborted() {
            emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted after znoise");
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
        }

        // Unconditionally force `raw_uid -> send2me_id` when `send2me_id` is available so Cloud của tôi never splits.
        if !info.raw_uid.is_empty() {
            let clean_s2m = canonical_conv_id(&sess.send2me_id, false);
            if !clean_s2m.is_empty() {
                noise_map.uid_map.insert(info.raw_uid.clone(), clean_s2m);
            } else if !noise_map.uid_map.contains_key(&info.raw_uid) {
                let fallback_self_conv = canonical_conv_id(&sess.uid, false);
                if !fallback_self_conv.is_empty() {
                    noise_map
                        .uid_map
                        .insert(info.raw_uid.clone(), fallback_self_conv);
                }
            }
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
            if is_aborted() {
                emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted during DB import chunk");
                let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
                return;
            }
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
                if is_aborted() {
                    emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted before chunk DB write");
                    let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
                    return;
                }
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

        if is_aborted() {
            emit_log(&event_tx, &repaint, "[MOBILE-SYNC] Aborted before final reconcile");
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
        }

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
            if is_aborted() {
                let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
                return;
            }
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

        if is_aborted() {
            let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
            return;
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
        if session_epoch.load(Ordering::Acquire) == captured_epoch {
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
            (repaint)();
        }
        let _ = itx.send(InternalMsg::MobileSyncFinished(info.public_key.clone()));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::API_TYPE;
    use image::RgbaImage;

    #[test]
    fn ws_url_always_includes_zpw_ver_and_type() {
        let u0 = build_ws_url_with_type("wss://ws3-msg.chat.zalo.me", 1700000000123, API_TYPE);
        assert_eq!(
            u0,
            "wss://ws3-msg.chat.zalo.me/?zpw_ver=698&zpw_type=30&t=1700000000123"
        );
        let u1 = build_ws_url_with_type("wss://msg1-wpa.chat.zalo.me/ws", 1700000000123, API_TYPE);
        assert_eq!(
            u1,
            "wss://msg1-wpa.chat.zalo.me/ws?zpw_ver=698&zpw_type=30&t=1700000000123"
        );
        let u2 = build_ws_url_with_type("wss://msg1-wpa.chat.zalo.me/ws?n=1", 999, API_TYPE);
        assert_eq!(
            u2,
            "wss://msg1-wpa.chat.zalo.me/ws?n=1&zpw_ver=698&zpw_type=30&t=999"
        );
        let u3 = build_ws_url_with_type("wss://msg1-wpa.chat.zalo.me/ws", 999, 24);
        assert_eq!(
            u3,
            "wss://msg1-wpa.chat.zalo.me/ws?zpw_ver=698&zpw_type=24&t=999"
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
            api_type: API_TYPE,
            sharefile_restricted_exts: Vec::new(),
            sharefile_chunk_size: 0,
            sharefile_max_bytes: 0,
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
        assert!(err.message.contains("212"));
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

    #[test]
    fn login_error_classification_separates_auth_rejected_from_transient() {
        for (code, msg) in [
            (-101, "Invalid session"),
            (-102, "Session expired"),
            (101, "Unauthorized"),
            (401, "Unauthorized"),
            (403, "Forbidden"),
            (-1001, "Token expired"),
        ] {
            match classify_login_error_code(code, msg) {
                LoginError::AuthRejected(c, _) => assert_eq!(c, code),
                LoginError::Transient(m) => {
                    panic!("expected AuthRejected for code={code}, got Transient({m})")
                }
            }
        }

        for (code, msg) in [
            (408, "Request Timeout"),
            (429, "Rate limit"),
            (500, "Internal Server Error"),
            (502, "Bad Gateway"),
            (503, "Service Unavailable"),
            (504, "Gateway Timeout"),
            (-10, "Server busy, try again"),
            (-500, "Temporary maintenance"),
        ] {
            match classify_login_error_code(code, msg) {
                LoginError::Transient(_) => {}
                LoginError::AuthRejected(c, m) => {
                    panic!("expected Transient for code={code} ({msg}), got AuthRejected({c}, {m})")
                }
            }
        }
    }

    #[test]
    fn parse_rich_content_preserves_brace_prefixed_webchat_text() {
        for raw_text in [
            "{not valid json at all",
            r#"{"key":"value","nested":[1,2,3]}"#,
            "{hello} world",
        ] {
            let item = json!({
                "uidFrom": "1000000000000000002",
                "idTo": "1000000000000000001",
                "msgId": "9601",
                "msgType": "webchat",
                "content": raw_text
            });
            let parsed = parse_ws_msg(&item, false, "1000000000000000001").expect("webchat parse");
            assert_eq!(parsed.content, raw_text);
            assert!(parsed.thumb_url.is_empty());
            assert!(parsed.file_url.is_empty());
        }

        // Non-webchat with invalid JSON starting with '{' must also keep original string.
        let weird = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9602",
            "msgType": "chat.custom",
            "content": "{not_json_literal"
        });
        let parsed_weird = parse_ws_msg(&weird, false, "1000000000000000001").expect("parse");
        assert_eq!(parsed_weird.content, "{not_json_literal");
    }

    #[test]
    fn ws_cursor_rejects_zero_and_negative_one_and_advances_monotonically() {
        for bad in [json!("0"), json!(0), json!("-1"), json!(-1), json!(""), json!("   ")] {
            let meta = extract_last_action_and_more(&json!({ "lastActionId": bad, "more": 1 }));
            assert_eq!(meta.last_action_id, None, "must reject lastActionId={bad}");
            assert!(!meta.is_reset_cursor);
            assert!(meta.more);
        }

        let valid = extract_last_action_and_more(&json!({ "lastActionId": "10050", "more": false }));
        assert_eq!(valid.last_action_id.as_deref(), Some("10050"));
        assert!(!valid.is_reset_cursor);
        assert!(!valid.more);

        let reset = extract_last_action_and_more(&json!({
            "lastActionId": "0",
            "resetLastActionId": "9000",
            "more": 0
        }));
        assert_eq!(reset.last_action_id.as_deref(), Some("9000"));
        assert!(reset.is_reset_cursor);

        let st = Storage::open_in_memory().unwrap();
        record_queue_cursor_monotonic(&st, "510_1", "0", false);
        assert_eq!(st.get_queue_last_id("510_1"), None);

        record_queue_cursor_monotonic(&st, "510_1", "1000", false);
        assert_eq!(st.get_queue_last_id("510_1").as_deref(), Some("1000"));

        // Older cursor must never overwrite newer cursor unless resetLastActionId=true.
        record_queue_cursor_monotonic(&st, "510_1", "999", false);
        assert_eq!(st.get_queue_last_id("510_1").as_deref(), Some("1000"));

        record_queue_cursor_monotonic(&st, "510_1", "1001", false);
        assert_eq!(st.get_queue_last_id("510_1").as_deref(), Some("1001"));

        // Explicit server reset allows moving cursor to resetLastActionId.
        record_queue_cursor_monotonic(&st, "510_1", "500", true);
        assert_eq!(st.get_queue_last_id("510_1").as_deref(), Some("500"));
    }

    #[test]
    fn parse_encrypted_api_response_enforces_decrypt_and_inner_error_code() {
        let enk = B64.encode([0x5Au8; 32]);

        // Inner error_code != 0 must fail when check_inner = true.
        let inner_err = json!({
            "error_code": 212,
            "error_message": "Message blocked"
        });
        let outer_err = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &inner_err.to_string()).unwrap()
        })
        .to_string();
        let err = parse_encrypted_api_response(&enk, &outer_err, true)
            .expect_err("inner error_code=212 must fail");
        assert!(err.contains("212"), "got: {err}");

        // Invalid ciphertext must return Err (never Ok(Value::String)).
        let bad_cipher = json!({
            "error_code": 0,
            "data": "not-valid-base64-ciphertext!!!"
        })
        .to_string();
        assert!(
            parse_encrypted_api_response(&enk, &bad_cipher, true).is_err(),
            "corrupted ciphertext must fail"
        );

        // Decrypted non-JSON payload must return Err.
        let non_json = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, "plain text not json").unwrap()
        })
        .to_string();
        assert!(
            parse_encrypted_api_response(&enk, &non_json, true).is_err(),
            "non-JSON decrypted payload must fail"
        );

        // Valid inner error_code == 0 returns parsed JSON.
        let inner_ok = json!({
            "error_code": 0,
            "data": { "msgId": "778899" }
        });
        let outer_ok = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &inner_ok.to_string()).unwrap()
        })
        .to_string();
        let parsed = parse_encrypted_api_response(&enk, &outer_ok, true).expect("valid response");
        assert_eq!(parsed["data"]["msgId"], "778899");
    }

    #[test]
    fn strict_image_url_validation_in_parse_rich_content_and_mediastore() {
        // File message where thumb equals dlfl.vn file URL -> thumb_url must be empty.
        let file_msg = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9701",
            "msgType": "share.file",
            "content": {
                "title": "spec.pdf",
                "thumb": "https://file-stal-14.dlfl.vn/gr/abc",
                "href": "https://file-stal-14.dlfl.vn/gr/abc"
            }
        });
        let m_file = parse_ws_msg(&file_msg, false, "1000000000000000001").unwrap();
        assert_eq!(m_file.thumb_url, "");

        // Video with valid .jxl thumb + .mp4 oriUrl -> keeps .jxl thumb, never falls back to .mp4.
        let vid_jxl = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9702",
            "msgType": "chat.video.msg",
            "content": {
                "thumb": "https://photo-stal-13.zdn.vn/gr/jxl/123/v.jxl",
                "normalUrl": "https://video-stal-3.zdn.vn/gr/123/v.mp4",
                "oriUrl": "https://cdn.example/clip.mp4"
            }
        });
        let m_vid = parse_ws_msg(&vid_jxl, false, "1000000000000000001").unwrap();
        assert_eq!(m_vid.thumb_url, "https://photo-stal-13.zdn.vn/gr/jxl/123/v.jxl");

        // Video with only .mp4 normalUrl/href and no valid thumb -> empty thumb_url.
        let vid_no_thumb = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9703",
            "msgType": "chat.video.msg",
            "content": {
                "thumb": "https://cdn.example/video.mp4?token=1",
                "oriUrl": "https://cdn.example/video.mp4"
            }
        });
        let m_vid2 = parse_ws_msg(&vid_no_thumb, false, "1000000000000000001").unwrap();
        assert_eq!(m_vid2.thumb_url, "");

        // Link card where thumb is same canonical path as href with extra query param -> rejected.
        let link_q = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9704",
            "msgType": "chat.recommended",
            "content": {
                "title": "Article",
                "href": "https://x.com/user/status/99",
                "thumb": "https://x.com/user/status/99?s=20"
            }
        });
        let m_link = parse_ws_msg(&link_q, false, "1000000000000000001").unwrap();
        assert_eq!(m_link.thumb_url, "");

        // Mediastore page must reject webpage/file/video non-image thumbs.
        let ms_resp = json!({
            "error_code": 0,
            "data": {
                "items": [
                    {
                        "id": 1,
                        "type": "link",
                        "title": "X Post",
                        "src_url": "https://x.com/user/status/99",
                        "thumb_url": "https://x.com/user/status/99?s=20",
                        "owner_id": 222,
                        "created_time": 1700000000000i64,
                        "global_msg_id": 9801
                    },
                    {
                        "id": 2,
                        "type": "file",
                        "file_name": "doc.pdf",
                        "src_url": "https://file-stal-14.dlfl.vn/gr/doc.pdf",
                        "thumb_url": "https://file-stal-14.dlfl.vn/gr/doc.pdf",
                        "owner_id": 222,
                        "created_time": 1700000001000i64,
                        "global_msg_id": 9802
                    },
                    {
                        "id": 3,
                        "type": "video",
                        "src_url": "https://cdn.example/v.mp4",
                        "normal_url": "https://cdn.example/v_norm.mp4",
                        "thumb_url": "https://cdn.example/v.mp4",
                        "owner_id": 222,
                        "created_time": 1700000002000i64,
                        "global_msg_id": 9803
                    }
                ],
                "has_more": false
            }
        });
        let (ms_msgs, _, _) = parse_mediastore_page(&ms_resp, "g10", "111");
        assert_eq!(ms_msgs.len(), 3);
        assert_eq!(ms_msgs[0].thumb_url, "");
        assert_eq!(ms_msgs[1].thumb_url, "");
        assert_eq!(ms_msgs[2].thumb_url, "");

        // MIME validation rejects video/audio/pdf/zip/html and accepts image/*.
        for bad_ct in [
            "video/mp4",
            "audio/mpeg",
            "application/pdf",
            "application/zip",
            "text/html; charset=utf-8",
            "application/json",
        ] {
            assert!(
                validate_image_content_type(Some(bad_ct)).is_err(),
                "must reject {bad_ct}"
            );
        }
        assert!(validate_image_content_type(Some("image/jpeg")).is_ok());
        assert!(validate_image_content_type(Some("image/jxl")).is_ok());
        assert!(validate_image_content_type(None).is_ok());
    }

    #[test]
    fn parse_ws_msg_location_handles_stringified_lon_lng_and_nested_coords() {
        let str_lng = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9710",
            "msgType": "chat.location.new",
            "content": { "title": "Hanoi", "lat": "21.0285", "lng": "105.8542" }
        });
        let m1 = parse_ws_msg(&str_lng, false, "1000000000000000001").unwrap();
        assert_eq!(m1.file_url, "https://maps.google.com/?q=21.0285,105.8542");

        let nested_params = json!({
            "uidFrom": "1000000000000000002",
            "idTo": "1000000000000000001",
            "msgId": "9711",
            "msgType": "chat.location.new",
            "content": {
                "title": "Da Nang",
                "params": r#"{"geo":{"latitude":"16.0544","longitude":"108.2022"}}"#
            }
        });
        let m2 = parse_ws_msg(&nested_params, false, "1000000000000000001").unwrap();
        assert_eq!(m2.file_url, "https://maps.google.com/?q=16.0544,108.2022");
    }

    #[test]
    fn compressed_png_disk_cache_roundtrip_legacy_bin_and_lru_prune() {
        let dir = std::env::temp_dir().join(format!(
            "lvz_disk_cache_test_{}_{}",
            std::process::id(),
            gen_req_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Atomic PNG write & readback roundtrip, significantly smaller than raw RGBA.
        let w = 64usize;
        let h = 64usize;
        let mut rgba = vec![0u8; w * h * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            *px = [30, 144, 255, 255];
        }
        let png_path = write_cached_image_png_atomic(&dir, "item1_a64", w, h, &rgba)
            .expect("atomic png write");
        assert!(png_path.exists());
        let png_len = std::fs::metadata(&png_path).unwrap().len();
        assert!(
            png_len < (rgba.len() / 8) as u64,
            "compressed PNG ({png_len} B) should be far smaller than raw RGBA ({} B)",
            rgba.len()
        );
        let (rw, rh, rrgba) = read_cached_image_rgba(&dir, "item1_a64").expect("png cache read");
        assert_eq!((rw, rh), (w, h));
        assert_eq!(rrgba, rgba);

        // 2. Legacy .bin fallback still decodes cleanly when no .png exists.
        let mut legacy = Vec::with_capacity(8 + 16);
        legacy.extend_from_slice(&2u32.to_le_bytes());
        legacy.extend_from_slice(&2u32.to_le_bytes());
        legacy.extend_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]);
        std::fs::write(dir.join("legacy_m260.bin"), &legacy).unwrap();
        let (lw, lh, lrgba) = read_cached_image_rgba(&dir, "legacy_m260").expect("legacy bin read");
        assert_eq!((lw, lh), (2, 2));
        assert_eq!(lrgba, &legacy[8..]);

        // 3. Startup LRU pruning removes stray .tmp files and enforces max_bytes cap.
        let prune_dir = dir.join("prune_sub");
        std::fs::create_dir_all(&prune_dir).unwrap();
        std::fs::write(prune_dir.join("orphan.tmp"), vec![0u8; 50]).unwrap();
        std::fs::write(prune_dir.join("a_01.png"), vec![1u8; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(prune_dir.join("b_02.png"), vec![2u8; 100]).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        std::fs::write(prune_dir.join("c_03.png"), vec![3u8; 100]).unwrap();

        let (removed, remaining) = prune_disk_cache_dir(&prune_dir, 150);
        assert!(removed >= 3, "expected orphan.tmp + 2 oldest files pruned, got {removed}");
        assert!(remaining <= 150, "remaining {remaining} must be <= 150");
        assert!(!prune_dir.join("orphan.tmp").exists());
        assert!(!prune_dir.join("a_01.png").exists());
        assert!(prune_dir.join("c_03.png").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gen_client_id_is_strictly_monotonic_and_trackers_deduplicate() {
        let mut prev = gen_client_id();
        for _ in 0..100 {
            let cur = gen_client_id();
            assert!(cur > prev, "gen_client_id must be strictly increasing");
            prev = cur;
        }

        let mut rt = ResolveTracker::default();
        let first = rt.filter_and_mark_groups(vec!["g123".to_string(), "123".to_string()]);
        assert_eq!(first, vec!["123".to_string()]);
        // In-flight duplicate is skipped.
        assert!(rt.filter_and_mark_groups(vec!["g123".to_string()]).is_empty());
        // Cooldown duplicate right after finish is also skipped.
        rt.finish_group("123");
        assert!(rt.filter_and_mark_groups(vec!["123".to_string()]).is_empty());

        let mut sc = StickerCacheState::default();
        assert!(!sc.is_neg_cached(999));
        sc.mark_failed(999);
        assert!(sc.is_neg_cached(999));

        let mut notified = RecentNotifiedIds::new();
        assert!(notified.insert_if_new("conv1:msg1".to_string()));
        assert!(!notified.insert_if_new("conv1:msg1".to_string()));
    }

    #[test]
    fn process_control_frame_routes_voip_and_formats_call_messages() {
        let st = Arc::new(Mutex::new(Storage::open_in_memory().unwrap()));
        let sess = SessionInfo {
            uid: "10001".to_string(),
            dkey: String::new(),
            display_name: "Me".to_string(),
            phone_number: String::new(),
            self_avatar_url: String::new(),
            send2me_id: String::new(),
            imei: "imei-test".to_string(),
            zpw_sek: "sek".to_string(),
            zpw_enk: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
            api_type: API_TYPE,
            sharefile_restricted_exts: Vec::new(),
            sharefile_chunk_size: 0,
            sharefile_max_bytes: 0,
        };
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();
        let async_files = Arc::new(AsyncFileWaiterHub::default());
        let session_epoch = Arc::new(AtomicU64::new(7));

        let now = now_ms();
        let frame = json!({
            "error_code": 0,
            "data": {
                "lastActionId": "9001",
                "more": false,
                "controls": [
                    {
                        "controlId": "c1",
                        "content": {
                            "act": "group_request",
                            "act_type": "voip",
                            "data": format!(r#"{{"callId":888,"uidN":"20002","callType":6,"ts":{now}}}"#)
                        }
                    }
                ]
            }
        });
        let meta = process_control_frame(
            &sess,
            &frame,
            &st,
            &event_tx,
            &repaint,
            &internal_tx,
            &async_files,
            &session_epoch,
            7,
        );
        assert_eq!(meta.last_action_id.as_deref(), Some("9001"));

        let imsg = internal_rx.try_recv().expect("expected VoipControlReceived");
        match imsg {
            InternalMsg::VoipControlReceived { ctrl, epoch } => {
                assert_eq!(epoch, 7);
                assert_eq!(ctrl["act"], "group_request");
                assert_eq!(ctrl["act_type"], "voip");
                assert_eq!(ctrl["data"]["callId"], 888);
            }
            _ => panic!("expected InternalMsg::VoipControlReceived"),
        }
        assert!(
            internal_rx.try_recv().is_err(),
            "voip group_request must not trigger UnknownGroupsDiscovered"
        );

        let calling_raw = json!({
            "uidFrom": "10001",
            "idTo": "20002",
            "msgId": "5001",
            "msgType": "chat.recommended",
            "content": {
                "action": "recommened.calling",
                "duration": 75,
                "title": "Cuộc gọi video đi",
                "params": r#"{"callType":3}"#
            }
        });
        let parsed_calling = parse_ws_msg(&calling_raw, false, "10001").unwrap();
        assert_eq!(parsed_calling.content, "[Cuộc gọi video đi • 1:15]");

        let recv_raw = json!({
            "uidFrom": "20002",
            "idTo": "10001",
            "msgId": "5002",
            "msgType": "chat.recommended",
            "content": {
                "action": "recommened.receivecall",
                "duration": 12,
                "title": "Cuộc gọi đến"
            }
        });
        let parsed_recv = parse_ws_msg(&recv_raw, false, "10001").unwrap();
        assert_eq!(parsed_recv.content, "[Cuộc gọi đến • 0:12]");

        let miss_raw = json!({
            "uidFrom": "20002",
            "idTo": "10001",
            "msgId": "5003",
            "msgType": "chat.recommended",
            "content": {
                "action": "recommened.misscall",
                "duration": 0,
                "title": "Cuộc gọi nhỡ"
            }
        });
        let parsed_miss = parse_ws_msg(&miss_raw, false, "10001").unwrap();
        assert_eq!(parsed_miss.content, "[Cuộc gọi nhỡ]");
    }

    #[test]
    fn jxl_extensionless_and_no_gr_fallback_candidates_cover_cdn_paths() {
        assert!(is_jxl_url("https://photo-stal-13.zdn.vn/no/jxl/tok123"));
        assert!(is_jxl_url("https://photo-stal-13.zdn.vn/gr/jxl/tok456?w=480"));
        assert!(!is_jxl_url("https://photo-stal-13.zdn.vn/gr/jpg/tok456.jpg"));

        let no_cands = jxl_fallback_candidates("https://photo-stal-13.zdn.vn/no/jxl/tok123?v=2");
        assert_eq!(
            no_cands.first().map(String::as_str),
            Some("https://photo-stal-13.zdn.vn/no/jpg/tok123?v=2")
        );
        assert!(no_cands.contains(&"https://photo-stal-13.zdn.vn/no/jpg/tok123.jpg?v=2".to_string()));
        assert!(no_cands.contains(&"https://photo-stal-13.zdn.vn/no/tok123?v=2".to_string()));

        let gr_cands = jxl_fallback_candidates("https://photo-stal-13.zdn.vn/gr/jxl/tok456");
        assert_eq!(
            gr_cands.first().map(String::as_str),
            Some("https://photo-stal-13.zdn.vn/gr/jpg/tok456")
        );
        assert!(gr_cands.contains(&"https://photo-stal-13.zdn.vn/gr/jpg/tok456.jpg".to_string()));

        // Extensionless /no/jxl/ tries /no/jpg/ first, then original, then variants.
        let fetch_cands = image_fetch_candidates("https://photo-stal-13.zdn.vn/no/jxl/tok123");
        assert_eq!(fetch_cands[0], "https://photo-stal-13.zdn.vn/no/jpg/tok123");
        assert_eq!(fetch_cands[1], "https://photo-stal-13.zdn.vn/no/jxl/tok123");

        // Non-/jpg/ Zalo paths (/no/...jpg, /gr/...jpg) also receive /jxl/ fallback candidates.
        let no_jpg_fetch = image_fetch_candidates("https://photo-stal-2.zdn.vn/no/hash1/tok.jpg?w=480");
        assert!(no_jpg_fetch.contains(&"https://photo-stal-2.zdn.vn/no/jxl/hash1/tok.jxl?w=480".to_string()));
        let gr_jpg_fetch = image_fetch_candidates("https://photo-stal-2.zdn.vn/gr/hash1/tok.jpg");
        assert!(gr_jpg_fetch.contains(&"https://photo-stal-2.zdn.vn/gr/jxl/hash1/tok.jxl".to_string()));
    }

    #[test]
    fn decode_image_bytes_enforces_limits_and_applies_exif_orientation() {
        // 1. Corrupt/oversized PNG header claiming 20000x20000 must fail bounds check without OOM.
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // RGBA8
        let mut fake_png = Vec::from(b"\x89PNG\r\n\x1a\n".as_slice());
        fake_png.extend_from_slice(&13u32.to_be_bytes());
        fake_png.extend_from_slice(b"IHDR");
        fake_png.extend_from_slice(&ihdr);
        fake_png.extend_from_slice(&[0u8; 4]);
        let err = decode_image_bytes(&fake_png).expect_err("oversized PNG dimensions must fail");
        assert!(
            err.contains("bounds") || err.contains("limit") || err.contains("Dimension") || err.contains("img"),
            "unexpected error: {err}"
        );

        // 2. JPEG with EXIF Orientation=6 (Rotate90) swaps 4x2 -> 2x4 on decode.
        let src = DynamicImage::ImageRgb8(ImageBuffer::from_pixel(4, 2, image::Rgb([200, 10, 20])));
        let mut raw_jpg = Vec::new();
        src.write_to(&mut Cursor::new(&mut raw_jpg), ImageFormat::Jpeg)
            .unwrap();
        let exif_app1: &[u8] = &[
            0xFF, 0xE1, 0x00, 0x22,
            b'E', b'x', b'i', b'f', 0x00, 0x00,
            b'I', b'I', 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00,
            0x01, 0x00,
            0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ];
        let mut rotated_jpg = Vec::with_capacity(raw_jpg.len() + exif_app1.len());
        rotated_jpg.extend_from_slice(&raw_jpg[..2]);
        rotated_jpg.extend_from_slice(exif_app1);
        rotated_jpg.extend_from_slice(&raw_jpg[2..]);

        let decoded = decode_image_bytes(&rotated_jpg).expect("rotated JPEG should decode");
        assert_eq!(
            (decoded.width(), decoded.height()),
            (2, 4),
            "EXIF orientation 6 (Rotate90) must transform 4x2 -> 2x4"
        );
    }

    #[test]
    fn image_fetch_early_returns_emit_failures_and_full_waiters_notify_all() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let st = Arc::new(Mutex::new(Storage::open_in_memory().unwrap()));
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();
            let epoch = Arc::new(AtomicU64::new(1));
            let deps = WorkerDeps {
                http: build_zalo_http_client().0,
                safe_public_http: build_safe_public_http_client(),
                cookie_jar: Arc::new(reqwest::cookie::Jar::default()),
                storage: st,
                event_tx,
                repaint: Arc::new(|| {}),
                img_sem: Arc::new(Semaphore::new(4)),
                img_inflight: Arc::new(Mutex::new(HashSet::new())),
                full_img_waiters: Arc::new(Mutex::new(HashMap::new())),
                sticker_sem: Arc::new(Semaphore::new(2)),
                sticker_cache: Arc::new(Mutex::new(StickerCacheState::default())),
                resolve_tracker: Arc::new(Mutex::new(ResolveTracker::default())),
                async_files: Arc::new(AsyncFileWaiterHub::default()),
                active_conv_id: Arc::new(Mutex::new(None)),
                latest_global_search_req_id: Arc::new(AtomicU64::new(0)),
                session_epoch: epoch.clone(),
                captured_epoch: 1,
                pin_locked: Arc::new(AtomicBool::new(false)),
            };

            // 1. Unsafe URL emits ImageFailed & FullImageFailed immediately.
            spawn_image_fetch(&deps, "javascript:alert(1)".to_string(), false);
            spawn_full_image_fetch(&deps, "file:///C:/secret.png".to_string());
            let ev1 = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let ev2 = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(ev1, AppEvent::ImageFailed { .. }));
            assert!(matches!(ev2, AppEvent::FullImageFailed { .. }));

            // 2. Concurrent / repeated FetchFullImage for same clean URL registers both raw URLs
            //    and emits FullImageFailed for both when the inflight fetch ends via !is_current_session().
            let stale_deps = WorkerDeps {
                captured_epoch: 999,
                ..deps.clone()
            };
            let permit = stale_deps.img_sem.clone().acquire_owned().await.unwrap();
            spawn_full_image_fetch(&stale_deps, "https://example.org/pic.jpg".to_string());
            spawn_full_image_fetch(&stale_deps, "  https://example.org/pic.jpg  ".to_string());
            drop(permit);

            let mut failed_urls = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while failed_urls.len() < 2 && tokio::time::Instant::now() < deadline {
                if let Ok(Some(AppEvent::FullImageFailed { url, .. })) =
                    tokio::time::timeout(Duration::from_millis(300), event_rx.recv()).await
                {
                    failed_urls.push(url);
                }
            }
            assert!(failed_urls.contains(&"https://example.org/pic.jpg".to_string()));
            assert!(failed_urls.contains(&"  https://example.org/pic.jpg  ".to_string()));
            assert!(stale_deps.full_img_waiters.lock().unwrap().is_empty());

            // 3. spawn_image_fetch on !is_current_session() also emits ImageFailed.
            spawn_image_fetch(&stale_deps, "https://example.org/thumb.jpg".to_string(), false);
            let ev3 = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(ev3, AppEvent::ImageFailed { ref url, .. } if url == "https://example.org/thumb.jpg"));
        });
    }

    #[test]
    fn parse_rich_content_params_fallback_ws_quote_and_ssrf_pinning() {
        // 1. parse_rich_content extracts URLs from nested params when top-level keys are absent.
        let rich = json!({
            "uidFrom": "20002",
            "idTo": "10001",
            "msgId": "9901",
            "msgType": "chat.photo.hd",
            "content": {
                "title": "Nested",
                "params": r#"{"thumbUrl":"https://cdn.example/p_thumb.jpg","hdUrl":"https://cdn.example/p_hd.jpg"}"#
            }
        });
        let m_rich = parse_ws_msg(&rich, false, "10001").unwrap();
        assert_eq!(m_rich.thumb_url, "https://cdn.example/p_thumb.jpg");
        assert_eq!(m_rich.file_url, "https://cdn.example/p_hd.jpg");
        assert!(is_photo_msg_type("chat.photo.hd"));
        assert!(is_photo_msg_type("Photo"));

        // 2. parse_ws_msg_with_meta cleans JSON/object quote payloads cleanly.
        let q_msg = json!({
            "uidFrom": "20002",
            "idTo": "10001",
            "msgId": "9902",
            "msgType": "webchat",
            "content": "Xem ảnh này",
            "quote": {
                "fromD": "Lan",
                "msg": r#"{"title":"Ảnh du lịch","thumb":"https://cdn.example/q.jpg"}"#
            }
        });
        let m_q = parse_ws_msg(&q_msg, false, "10001").unwrap();
        assert_eq!(m_q.quote_preview, "Lan: Ảnh du lịch");

        // 3. WorkerHandle::new_for_test & shutdown_and_wait finishes cleanly without blocking.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let wh = WorkerHandle::new_for_test(tx);
        wh.shutdown_and_wait();
        assert!(matches!(rx.try_recv(), Ok(UiCommand::Shutdown)));

        // 4. SsrfSafeDnsResolver + safe_public_http block localhost & loopback without connecting.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let client = build_safe_public_http_client();
            let err_ip = fetch_bounded_public_bytes(
                &client,
                &format!("http://127.0.0.1:{port}/secret"),
                1024,
                2,
            )
            .await
            .expect_err("loopback IP must be blocked");
            assert!(err_ip.contains("Blocked"), "got: {err_ip}");

            let err_host = fetch_bounded_public_bytes(
                &client,
                &format!("http://localhost:{port}/secret"),
                1024,
                2,
            )
            .await
            .expect_err("localhost must be blocked");
            assert!(err_host.contains("Blocked"), "got: {err_host}");

            use reqwest::dns::Resolve;
            let resolver = SsrfSafeDnsResolver;
            let name: reqwest::dns::Name = "localhost".parse().unwrap();
            assert!(resolver.resolve(name).await.is_err());
        });
    }

    fn build_test_worker_ctx(storage: Storage) -> (WorkerCtx, mpsc::UnboundedReceiver<AppEvent>) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (call_ev_tx, _call_ev_rx) = mpsc::unbounded_channel();
        let (ai_ev_tx, _ai_ev_rx) = mpsc::unbounded_channel();
        let (call_signal_tx, _call_signal_rx) = mpsc::unbounded_channel();
        let (http, cookie_jar) = build_zalo_http_client();
        let safe_public_http = build_safe_public_http_client();
        let (pin_record, pin_corrupt_locked, _) = init_pin_state_on_boot(&storage);
        let pin_locked_now = pin_corrupt_locked
            || pin_record
                .as_ref()
                .is_some_and(|rec| rec.enabled && rec.locked);
        let ctx = WorkerCtx {
            http,
            safe_public_http,
            cookie_jar,
            storage: Arc::new(Mutex::new(storage)),
            event_tx,
            repaint: Arc::new(|| {}),
            imei: "test-imei".to_string(),
            session: None,
            qr_cancel: None,
            ws_cancel: None,
            ws_repull_tx: None,
            img_sem: Arc::new(Semaphore::new(2)),
            img_inflight: Arc::new(Mutex::new(HashSet::new())),
            full_img_waiters: Arc::new(Mutex::new(HashMap::new())),
            sticker_sem: Arc::new(Semaphore::new(2)),
            sticker_cache: Arc::new(Mutex::new(StickerCacheState::default())),
            resolve_tracker: Arc::new(Mutex::new(ResolveTracker::default())),
            mobile_sync: None,
            last_auto_transfer_ts: 0,
            hist_cooldown: HashMap::new(),
            async_files: Arc::new(AsyncFileWaiterHub::default()),
            active_conv_id: Arc::new(Mutex::new(None)),
            latest_global_search_req_id: Arc::new(AtomicU64::new(0)),
            session_epoch: Arc::new(AtomicU64::new(1)),
            sync_in_flight: Arc::new(AtomicBool::new(false)),
            in_offline_retry: false,
            call_bridge: CallBridge::new(call_ev_tx),
            active_call: ActiveCallTracker::default(),
            call_signal_tx,
            update_http_api: crate::updater::build_update_http_client(Duration::from_secs(5)),
            update_http_dl: crate::updater::build_update_http_client(Duration::from_secs(5)),
            update_check_inflight: Arc::new(AtomicBool::new(false)),
            update_download_inflight: Arc::new(AtomicBool::new(false)),
            update_download_cancel: None,
            ai_bridge: AiBridge::new(ai_ev_tx),
            ai_settings: AiAddonSettings::default(),
            ai_addon_exe: None,
            ai_addon_asset: None,
            ai_addon_check_inflight: Arc::new(AtomicBool::new(false)),
            ai_addon_dl_inflight: Arc::new(AtomicBool::new(false)),
            ai_addon_dl_cancel: None,
            ai_active_streaming: HashMap::new(),
            ai_model_req_id: 0,
            pin_record,
            pin_corrupt_locked,
            pin_recovery_qr_pending: false,
            pin_recovery_expected_uid: String::new(),
            conv_pin_recovery_target: None,
            pin_locked: Arc::new(AtomicBool::new(pin_locked_now)),
            login_mode: LoginClientMode::Web,
        };
        (ctx, event_rx)
    }

    fn drain_events(rx: &mut mpsc::UnboundedReceiver<AppEvent>) -> Vec<AppEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[test]
    fn pin_boot_lock_corrupt_fail_closed_and_privacy_redaction() {
        // 1. Unlocked enabled PIN stored in SQLite must boot locked (fail-closed) and persist locked=true.
        let st = Storage::open_in_memory().unwrap();
        st.set_kv("uid", "10000001").unwrap();
        let rec = setup_or_change_pin("24680", 300, "10000001".to_string()).unwrap();
        assert!(!rec.locked);
        st.set_pin_record_raw(&protect_pin_record_b64(&rec).unwrap())
            .unwrap();

        let (boot_rec, corrupt, boot_snap) = init_pin_state_on_boot(&st);
        assert!(!corrupt);
        assert!(boot_snap.has_pin);
        assert!(boot_snap.enabled);
        assert!(boot_snap.locked);
        assert!(boot_rec.as_ref().unwrap().locked);
        let persisted_after = unprotect_pin_record_b64(&st.get_pin_record_raw().unwrap())
            .unwrap()
            .unwrap();
        assert!(persisted_after.locked);

        // 2. While locked, WorkerCtx::emit redacts NotifyUser and SetPinEnabled/SetupPin cannot bypass lock.
        let (mut ctx, mut rx) = build_test_worker_ctx(st);
        assert!(ctx.is_pin_locked());
        ctx.emit(AppEvent::NotifyUser {
            conv_id: "100".to_string(),
            category: NotificationCategory::DirectMessage,
            title: "Alice".to_string(),
            body: "OTP của bạn là 999888".to_string(),
        });
        let evs = drain_events(&mut rx);
        assert!(matches!(
            evs.as_slice(),
            [AppEvent::NotifyUser { title, body, .. }]
                if title == "LVZ (Đang khóa)"
                    && body == "Có tin nhắn mới — mở khóa PIN để xem chi tiết."
        ));

        // 3. Cannot disable PIN or change PIN while locked, even with the right PIN.
        handle_set_pin_enabled(&mut ctx, "24680".to_string(), false);
        let _ = drain_events(&mut rx);
        assert!(ctx.is_pin_locked());
        assert!(ctx.pin_record.is_some());

        handle_setup_pin(&mut ctx, Some("24680".to_string()), "11111".to_string(), 60);
        let _ = drain_events(&mut rx);
        assert!(ctx.is_pin_locked());

        // 4. Unlocking allows unredacted notifications and valid auto-lock/disable operations.
        assert!(handle_unlock_with_pin(&mut ctx, "24680".to_string()));
        assert!(!ctx.is_pin_locked());
        let _ = drain_events(&mut rx);
        ctx.emit(AppEvent::NotifyUser {
            conv_id: "100".to_string(),
            category: NotificationCategory::DirectMessage,
            title: "Alice".to_string(),
            body: "Xin chào".to_string(),
        });
        let unlocked_evs = drain_events(&mut rx);
        assert!(matches!(
            unlocked_evs.as_slice(),
            [AppEvent::NotifyUser { title, body, .. }] if title == "Alice" && body == "Xin chào"
        ));

        handle_update_pin_auto_lock(&mut ctx, 120);
        let _ = drain_events(&mut rx);
        assert_eq!(ctx.pin_record.as_ref().unwrap().auto_lock_secs, 120);

        handle_set_pin_enabled(&mut ctx, "24680".to_string(), false);
        let _ = drain_events(&mut rx);
        assert!(ctx.pin_record.is_none());
        assert!(ctx.storage.lock().unwrap().get_pin_record_raw().is_none());

        // 5. Corrupt/tampered DPAPI PIN record fails closed with pin_corrupt_locked=true.
        let st_bad = Storage::open_in_memory().unwrap();
        st_bad.set_kv("uid", "10000002").unwrap();
        st_bad.set_pin_record_raw("tampered-not-valid-dpapi").unwrap();
        let (bad_rec, bad_corrupt, bad_snap) = init_pin_state_on_boot(&st_bad);
        assert!(bad_rec.is_none());
        assert!(bad_corrupt);
        assert!(bad_snap.has_pin);
        assert!(bad_snap.enabled);
        assert!(bad_snap.locked);
        assert!(bad_snap.recovery_error.is_some());

        let (mut bad_ctx, mut bad_rx) = build_test_worker_ctx(st_bad);
        assert!(bad_ctx.is_pin_locked());
        assert!(!handle_unlock_with_pin(&mut bad_ctx, "00000".to_string()));
        let bad_evs = drain_events(&mut bad_rx);
        assert!(matches!(
            bad_evs.last(),
            Some(AppEvent::PinVerifyFailed { error, state })
                if error.contains("Quên mã PIN") && state.locked
        ));
    }

    #[test]
    fn pin_wrong_attempts_persist_cooldown_across_restarts() {
        let tmp_dir =
            std::env::temp_dir().join(format!("lvz_pin_persist_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let db_path = tmp_dir.join("pin_test.db");

        {
            let st = Storage::open_at(&db_path).unwrap();
            let (mut ctx, mut rx) = build_test_worker_ctx(st);
            handle_setup_pin(&mut ctx, None, "13579".to_string(), 300);
            handle_lock_now(&mut ctx);
            let _ = drain_events(&mut rx);
            assert!(ctx.is_pin_locked());

            // 4 wrong PIN attempts trigger 15s cooldown and persist to SQLite.
            for _ in 0..4 {
                assert!(!handle_unlock_with_pin(&mut ctx, "00000".to_string()));
            }
            let evs = drain_events(&mut rx);
            assert!(matches!(
                evs.last(),
                Some(AppEvent::PinVerifyFailed { state, .. })
                    if state.failed_attempts == 4 && state.cooldown_remaining_secs > 0
            ));
        }

        // Re-open SQLite in a fresh WorkerCtx (simulating app restart): cooldown must persist & block right PIN!
        {
            let st2 = Storage::open_at(&db_path).unwrap();
            let (mut ctx2, mut rx2) = build_test_worker_ctx(st2);
            assert!(ctx2.is_pin_locked());
            let snap = ctx2.pin_snapshot(None);
            assert_eq!(snap.failed_attempts, 4);
            assert!(snap.cooldown_remaining_secs > 0);

            assert!(!handle_unlock_with_pin(&mut ctx2, "13579".to_string()));
            assert!(ctx2.is_pin_locked());
            let evs2 = drain_events(&mut rx2);
            assert!(matches!(
                evs2.last(),
                Some(AppEvent::PinVerifyFailed { error, state })
                    if error.contains("thử lại sau") && state.locked && state.failed_attempts == 4
            ));
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn forgot_pin_qr_recovery_rejects_uid_mismatch_and_preserves_db_on_match() {
        let mut st = Storage::open_in_memory().unwrap();
        st.set_kv("uid", "10000001").unwrap();
        st.set_kv("zpw_sek", "live-sek-token").unwrap();
        st.ensure_direct_conversation("20000002", "Alice", "").unwrap();
        st.insert_message(&ChatMessage {
            msg_id: "7001".to_string(),
            cli_msg_id: "7001".to_string(),
            conv_id: "20000002".to_string(),
            sender_id: "20000002".to_string(),
            sender_name: "Alice".to_string(),
            content: "Lịch sử quan trọng".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();
        st.upsert_user_profiles(&[(
            "20000002".to_string(),
            "Alice".to_string(),
            "https://cdn.example/a.jpg".to_string(),
        )])
        .unwrap();
        st.upsert_ai_message(&AiMessageRecord {
            id: "ai-1".to_string(),
            role: "assistant".to_string(),
            mode: "chat".to_string(),
            content: "AI note".to_string(),
            attachment_name: String::new(),
            attachment_path: String::new(),
            image_path: String::new(),
            file_path: String::new(),
            file_name: String::new(),
            file_size: 0,
            citations: Vec::new(),
            timestamp_ms: 1_700_000_000_001,
            is_error: false,
            streaming: false,
        })
        .unwrap();

        let rec = setup_or_change_pin("98765", 300, "10000001".to_string()).unwrap();
        st.set_pin_record_raw(&protect_pin_record_b64(&rec).unwrap())
            .unwrap();

        let (mut ctx, mut rx) = build_test_worker_ctx(st);
        assert!(ctx.is_pin_locked());

        // 1. Prepare QR recovery: clears ONLY zpw_sek, preserves all user/chat/AI data.
        prepare_forgot_pin_qr_recovery_state(&mut ctx);
        assert!(ctx.pin_recovery_qr_pending);
        assert_eq!(ctx.pin_recovery_expected_uid, "10000001");
        {
            let guard = ctx.storage.lock().unwrap();
            assert_eq!(guard.get_kv("zpw_sek").as_deref(), Some(""));
            assert_eq!(guard.total_message_count(), 1);
            assert_eq!(guard.load_conversations().unwrap().len(), 1);
            assert_eq!(guard.get_user_name("20000002").as_deref(), Some("Alice"));
            assert_eq!(guard.load_ai_messages(10).unwrap().len(), 1);
        }
        let _ = drain_events(&mut rx);

        // 2. Wrong account scans recovery QR -> FAIL CLOSED without wiping DB or unlocking PIN!
        let wrong_sess = SessionInfo {
            uid: "99999999".to_string(),
            dkey: String::new(),
            display_name: "Other User".to_string(),
            phone_number: String::new(),
            self_avatar_url: String::new(),
            send2me_id: String::new(),
            imei: "test-imei".to_string(),
            zpw_sek: "other-sek".to_string(),
            zpw_enk: String::new(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
            api_type: API_TYPE,
            sharefile_restricted_exts: Vec::new(),
            sharefile_chunk_size: 0,
            sharefile_max_bytes: 0,
        };
        assert!(!verify_and_apply_qr_recovery_session(&mut ctx, &wrong_sess));
        assert!(ctx.is_pin_locked());
        assert!(!ctx.pin_recovery_qr_pending);
        let mismatch_evs = drain_events(&mut rx);
        assert!(mismatch_evs.iter().any(|ev| matches!(
            ev,
            AppEvent::PinStateChanged(s) if s.locked && s.recovery_error.is_some()
        )));
        {
            let guard = ctx.storage.lock().unwrap();
            assert_eq!(guard.total_message_count(), 1);
            assert!(guard.get_pin_record_raw().is_some());
        }

        // 3. Correct account scans recovery QR (canonicalizing "u10000001" == "10000001") -> unlocks & preserves 100% DB!
        prepare_forgot_pin_qr_recovery_state(&mut ctx);
        let _ = drain_events(&mut rx);
        let right_sess = SessionInfo {
            uid: "u10000001".to_string(),
            ..wrong_sess
        };
        assert!(verify_and_apply_qr_recovery_session(&mut ctx, &right_sess));
        assert!(!ctx.is_pin_locked());
        assert!(ctx.pin_record.is_none());
        let ok_evs = drain_events(&mut rx);
        assert!(ok_evs.iter().any(|ev| matches!(
            ev,
            AppEvent::PinStateChanged(s) if !s.has_pin && !s.locked && s.recovery_error.is_none()
        )));
        {
            let guard = ctx.storage.lock().unwrap();
            assert!(guard.get_pin_record_raw().is_none());
            assert_eq!(guard.total_message_count(), 1);
            assert_eq!(guard.load_conversations().unwrap().len(), 1);
            assert_eq!(guard.get_user_name("20000002").as_deref(), Some("Alice"));
            assert_eq!(guard.load_ai_messages(10).unwrap().len(), 1);
        }

        // 4. Per-conversation QR recovery emits ConvPinQrRecovered for matching UID and preserves App PIN if configured.
        let app_rec = setup_or_change_pin("11111", 300, "10000001".to_string()).unwrap();
        ctx.pin_record = Some(app_rec);
        ctx.conv_pin_recovery_target = Some("u20000002".to_string());
        prepare_forgot_pin_qr_recovery_state(&mut ctx);
        let _ = drain_events(&mut rx);
        assert!(verify_and_apply_qr_recovery_session(&mut ctx, &right_sess));
        assert!(ctx.pin_record.is_some());
        let conv_evs = drain_events(&mut rx);
        assert!(conv_evs.iter().any(|ev| matches!(
            ev,
            AppEvent::ConvPinQrRecovered { conv_id } if conv_id == "u20000002"
        )));
    }

    #[test]
    fn content_disposition_and_attachment_filename_resolution_preserve_unicode_and_ext() {
        // 1. RFC 5987 UTF-8 filename* with Vietnamese + precedence over fallback filename="..."
        let hdr = r#"attachment; filename="fallback.bin"; filename*=UTF-8''B%C3%A1o%20c%C3%A1o%20th%C3%A1ng%2012%20%28b%E1%BA%A3n%20cu%E1%BB%91i%29.xlsx"#;
        assert_eq!(
            parse_content_disposition_filename(hdr).as_deref(),
            Some("Báo cáo tháng 12 (bản cuối).xlsx")
        );

        // 2. Quoted filename="..." with semicolon inside quotes & Vietnamese UTF-8
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="Hợp đồng; mẫu 01.pdf"; size=12"#)
                .as_deref(),
            Some("Hợp đồng; mẫu 01.pdf")
        );

        // 3. Traversal and reserved names are neutralized while preserving extension
        assert_eq!(
            sanitize_attachment_filename("../../evil/CON.pdf"),
            "_CON.pdf"
        );
        let long_name = format!("{}.docx", "x".repeat(220));
        let clean_long = sanitize_attachment_filename(&long_name);
        assert!(clean_long.ends_with(".docx"), "got {clean_long}");

        // 4. resolve_attachment_filename never defaults extensionless files to .txt
        assert_eq!(
            resolve_attachment_filename("Makefile", None, "https://cdn.example/hash123", Some("application/octet-stream")),
            "Makefile"
        );
        assert_eq!(
            resolve_attachment_filename("README", None, "https://cdn.example/README", Some("text/plain")),
            "README"
        );
        // Missing message name rescued by Content-Disposition or Content-Type
        assert_eq!(
            resolve_attachment_filename("", Some(r#"attachment; filename="Hóa đơn.pdf""#), "https://cdn.example/blob", Some("application/octet-stream")),
            "Hóa đơn.pdf"
        );
        assert_eq!(
            resolve_attachment_filename("", None, "https://cdn.example/blob_id", Some("application/pdf")),
            "blob_id.pdf"
        );

        // 5. chat.file and nested params fileName/fileExt extraction
        let chat_file_msg = json!({
            "uidFrom": "20002",
            "idTo": "10001",
            "msgId": "9910",
            "msgType": "chat.file",
            "content": {
                "title": "Hợp đồng",
                "params": r#"{"fileName":"Hợp đồng lao động.docx","fileUrl":"https://file-stal-14.dlfl.vn/gr/abc","totalSize":4096}"#
            }
        });
        let parsed = parse_ws_msg(&chat_file_msg, false, "10001").unwrap();
        assert_eq!(parsed.msg_type, "chat.file");
        assert_eq!(parsed.file_url, "https://file-stal-14.dlfl.vn/gr/abc");
        assert_eq!(parsed.content, "[File] Hợp đồng lao động.docx (4.0 KB)");
    }

    #[test]
    fn mock_tcp_download_preserves_exact_bytes_resolves_cd_and_rejects_errors() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let tmp_root =
                std::env::temp_dir().join(format!("lvz_dl_test_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&tmp_root).unwrap();

            // Binary payload with NULs, high bytes, CRLF, and exact signature — must survive unmodified.
            let exact_payload: Vec<u8> = vec![
                0x25, 0x50, 0x44, 0x46, 0x2D, 0x31, 0x2E, 0x37, 0x0D, 0x0A, 0x00, 0xFF, 0xFE, 0x80,
                0x99, 0x00, 0x42, 0x43, 0x0A,
            ];
            let payload_clone = exact_payload.clone();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let server = tokio::spawn(async move {
                for _ in 0..5 {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    let p = payload_clone.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req_text = String::from_utf8_lossy(&buf[..n]);
                        let path = req_text
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        if path == "/ok-direct" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                                p.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&p).await;
                        } else if path == "/ok-cd-stage" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename*=UTF-8''T%C3%A0i%20li%E1%BB%87u%20g%E1%BB%91c.pdf\r\nConnection: close\r\n\r\n",
                                p.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&p).await;
                        } else if path == "/not-found" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found")
                                .await;
                        } else if path == "/empty" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else if path == "/html-err" {
                            let body = b"<!DOCTYPE html><html><body>Expired link</body></html>";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        }
                    });
                }
            });

            let jar = Arc::new(reqwest::cookie::Jar::default());
            let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});

            // Case 1: Direct save to dest_path preserves exact bytes and removes .part file.
            let dest1 = tmp_root.join("Hợp đồng gốc.pdf");
            let (tx1, mut rx1) = mpsc::unbounded_channel();
            download_attached_file_core(
                1,
                format!("http://127.0.0.1:{port}/ok-direct"),
                "Hợp đồng gốc.pdf".to_string(),
                Some(dest1.clone()),
                Arc::clone(&jar),
                String::new(),
                tx1,
                Arc::clone(&repaint),
                false,
            )
            .await;
            let evs1 = drain_events(&mut rx1);
            assert!(
                evs1.iter().any(|e| matches!(
                    e,
                    AppEvent::FileDownloadCompleted { req_id: 1, path, bytes, .. }
                        if path == &dest1 && *bytes == exact_payload.len() as u64
                )),
                "evs1={evs1:?}"
            );
            assert_eq!(std::fs::read(&dest1).unwrap(), exact_payload);
            assert!(!tmp_root.join("Hợp đồng gốc.pdf.part").exists());

            // Case 2: dest_path = None stages file with Content-Disposition UTF-8 filename.
            let (tx2, mut rx2) = mpsc::unbounded_channel();
            download_attached_file_core(
                2,
                format!("http://127.0.0.1:{port}/ok-cd-stage"),
                String::new(),
                None,
                Arc::clone(&jar),
                String::new(),
                tx2,
                Arc::clone(&repaint),
                false,
            )
            .await;
            let evs2 = drain_events(&mut rx2);
            let staged_path = evs2
                .iter()
                .find_map(|e| match e {
                    AppEvent::FileDownloadReadyForSaveAs {
                        req_id: 2,
                        staged_path,
                        filename,
                        bytes,
                    } => {
                        assert_eq!(filename, "Tài liệu gốc.pdf");
                        assert_eq!(*bytes, exact_payload.len() as u64);
                        Some(staged_path.clone())
                    }
                    _ => None,
                })
                .expect("must emit FileDownloadReadyForSaveAs");
            assert_eq!(std::fs::read(&staged_path).unwrap(), exact_payload);
            let moved_dst = tmp_root.join("Tài liệu gốc.pdf");
            crate::win_native::move_downloaded_file(&staged_path, &moved_dst).unwrap();
            assert_eq!(std::fs::read(&moved_dst).unwrap(), exact_payload);
            if let Some(p) = staged_path.parent() {
                let _ = std::fs::remove_dir(p);
            }

            // Case 3: Non-2xx (404), empty body (0 bytes), and HTML error page all fail without writing file.
            for (rid, ep, dst_name) in [
                (3u64, "/not-found", "err404.pdf"),
                (4u64, "/empty", "empty.pdf"),
                (5u64, "/html-err", "badhtml.pdf"),
            ] {
                let bad_dst = tmp_root.join(dst_name);
                let (tx_b, mut rx_b) = mpsc::unbounded_channel();
                download_attached_file_core(
                    rid,
                    format!("http://127.0.0.1:{port}{ep}"),
                    dst_name.to_string(),
                    Some(bad_dst.clone()),
                    Arc::clone(&jar),
                    String::new(),
                    tx_b,
                    Arc::clone(&repaint),
                    false,
                )
                .await;
                let evs_b = drain_events(&mut rx_b);
                assert!(
                    evs_b
                        .iter()
                        .any(|e| matches!(e, AppEvent::FileDownloadFailed { req_id, .. } if *req_id == rid)),
                    "expected failure for {ep}: {evs_b:?}"
                );
                assert!(!bad_dst.exists());
                assert!(!tmp_root.join(format!("{dst_name}.part")).exists());
            }

            server.abort();
            let _ = std::fs::remove_dir_all(&tmp_root);
        });
    }

    #[test]
    fn switch_login_mode_relogin_clears_only_sek_and_preserves_all_local_data() {
        let mut st = Storage::open_in_memory().unwrap();
        st.set_kv("uid", "10000001").unwrap();
        st.set_kv("zpw_sek", "old-web-sek").unwrap();
        st.upsert_user_profiles(&[(
            "20000002".to_string(),
            "Alice".to_string(),
            String::new(),
        )])
        .unwrap();
        st.update_conversation_preview(
            "u20000002",
            "20000002",
            "Alice",
            false,
            "Hi",
            1_700_000_000_000,
            0,
        )
        .unwrap();
        st.insert_message(&ChatMessage {
            msg_id: "m1".to_string(),
            cli_msg_id: "c1".to_string(),
            conv_id: "u20000002".to_string(),
            sender_id: "20000002".to_string(),
            sender_name: "Alice".to_string(),
            content: "Secret local history".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();
        let rec = setup_or_change_pin("24680", 300, "10000001".to_string()).unwrap();
        st.set_pin_record_raw(&protect_pin_record_b64(&rec).unwrap())
            .unwrap();

        let (mut ctx, mut rx) = build_test_worker_ctx(st);
        assert_eq!(ctx.login_mode, LoginClientMode::Web);
        prepare_login_mode_relogin_state(&mut ctx, LoginClientMode::DesktopApp);

        assert_eq!(ctx.login_mode, LoginClientMode::DesktopApp);
        assert!(ctx.session.is_none());
        let evs = drain_events(&mut rx);
        assert!(evs
            .iter()
            .any(|ev| matches!(ev, AppEvent::LoginClientModeChanged(LoginClientMode::DesktopApp))));

        let guard = ctx.storage.lock().unwrap();
        assert_eq!(guard.get_kv("zpw_sek").as_deref(), Some(""));
        assert_eq!(guard.total_message_count(), 1);
        assert_eq!(guard.load_conversations().unwrap().len(), 1);
        assert_eq!(guard.get_user_name("20000002").as_deref(), Some("Alice"));
        assert!(guard.get_pin_record_raw().is_some());
    }

    #[test]
    fn parse_pinned_topics_response_handles_group_items_and_friendboard_data() {
        let group_dec = json!({
            "items": [{
                "id": "top_101",
                "type": 2,
                "creatorId": "20000002",
                "createTime": 1700000500i64,
                "params": "{\"client_msg_id\":\"cli_101\",\"global_msg_id\":\"900101\",\"senderUid\":\"20000002\",\"senderName\":\"Alice\",\"title\":\"Lịch họp 14h\",\"msg_type\":1}"
            }, {
                "id": "top_102",
                "type": 2,
                "creatorId": "30000003",
                "editTime": 1700000600000i64,
                "params": {
                    "client_msg_id": "cli_102",
                    "global_msg_id": "900102",
                    "msg_type": 32,
                    "thumb": "https://f.zalo.me/thumb.jpg"
                }
            }],
            "boardVersion": 88
        });
        let (g_items, g_ver) = parse_pinned_topics_response("555666", &group_dec, true);
        assert_eq!(g_ver, 88);
        assert_eq!(g_items.len(), 2);
        assert_eq!(g_items[0].conv_id, "g555666");
        assert_eq!(g_items[0].topic_id, "top_101");
        assert_eq!(g_items[0].topic_type, 2);
        assert_eq!(g_items[0].msg_id, "900101");
        assert_eq!(g_items[0].cli_msg_id, "cli_101");
        assert_eq!(g_items[0].sender_name, "Alice");
        assert_eq!(g_items[0].preview, "Lịch họp 14h");
        assert_eq!(g_items[0].create_time_ms, 1_700_000_500_000);
        assert_eq!(g_items[1].preview, "[Hình ảnh]");
        assert_eq!(g_items[1].thumb_url, "https://f.zalo.me/thumb.jpg");

        let friend_dec = json!({
            "data": [{
                "topicId": "f_777",
                "topicType": 2,
                "creatorId": "40000004",
                "createTime": 1700000700000i64,
                "params": "{\"client_msg_id\":\"c_777\",\"global_msg_id\":\"g_777\",\"senderUid\":\"40000004\",\"senderName\":\"Bob\",\"title\":\"Số tài khoản mới\",\"msg_type\":1}"
            }],
            "version": 19
        });
        let (f_items, f_ver) = parse_pinned_topics_response("u40000004", &friend_dec, false);
        assert_eq!(f_ver, 19);
        assert_eq!(f_items.len(), 1);
        assert_eq!(f_items[0].conv_id, "40000004");
        assert_eq!(f_items[0].topic_id, "f_777");
        assert_eq!(f_items[0].preview, "Số tài khoản mới");
    }

    #[test]
    fn build_pin_message_topic_params_maps_text_photo_file_and_self_uid() {
        let text_msg = ChatMessage {
            msg_id: "m_1".to_string(),
            cli_msg_id: "c_1".to_string(),
            conv_id: "u20000002".to_string(),
            sender_id: "0".to_string(),
            sender_name: "Me".to_string(),
            content: "Nội dung quan trọng".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: true,
            msg_type: "webchat".to_string(),
        };
        let p_text = build_pin_message_topic_params(&text_msg, "10000001");
        assert_eq!(p_text["senderUid"], "10000001");
        assert_eq!(p_text["global_msg_id"], "m_1");
        assert_eq!(p_text["client_msg_id"], "c_1");
        assert_eq!(p_text["msg_type"], 1);
        assert_eq!(p_text["title"], "Nội dung quan trọng");

        let photo_msg = ChatMessage {
            msg_id: "m_2".to_string(),
            cli_msg_id: "".to_string(),
            conv_id: "g99".to_string(),
            sender_id: "20000002".to_string(),
            sender_name: "Alice".to_string(),
            content: "".to_string(),
            thumb_url: "https://cdn.example/pic.jpg".to_string(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: false,
            msg_type: "chat.photo".to_string(),
        };
        let p_photo = build_pin_message_topic_params(&photo_msg, "10000001");
        assert_eq!(p_photo["client_msg_id"], "m_2");
        assert_eq!(p_photo["msg_type"], 32);
        assert_eq!(p_photo["thumb"], "https://cdn.example/pic.jpg");
    }

    #[test]
    fn sharefile_config_parses_setttings_and_blocks_restricted_exts() {
        let info = json!({
            "setttings": {
                "features": {
                    "sharefile": {
                        "restricted_ext_file": [".BAT", "ps1", "exe"],
                        "chunk_size_file": 512000,
                        "max_size_share_file_v3": 500
                    }
                }
            }
        });
        let (exts, chunk_size, max_bytes) = parse_sharefile_session_config(&info);
        assert_eq!(exts, vec!["bat", "ps1", "exe"]);
        assert_eq!(chunk_size, 512_000);
        assert_eq!(max_bytes, 500 * 1024 * 1024);

        let session = SessionInfo {
            uid: "1".to_string(),
            dkey: String::new(),
            display_name: "U".to_string(),
            phone_number: String::new(),
            self_avatar_url: String::new(),
            send2me_id: String::new(),
            imei: "imei-x".to_string(),
            zpw_sek: "sek".to_string(),
            zpw_enk: String::new(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
            api_type: API_TYPE,
            sharefile_restricted_exts: exts,
            sharefile_chunk_size: chunk_size,
            sharefile_max_bytes: max_bytes,
        };
        assert_eq!(session.upload_chunk_size(), 512_000);
        assert_eq!(session.max_file_size_bytes(), 500 * 1024 * 1024);
        assert!(session.is_restricted_file_ext("exe"));
        assert!(session.is_restricted_file_ext("ps1"));
        assert!(!session.is_restricted_file_ext("pdf"));

        assert!(check_restricted_upload_file(&session, "payload.EXE").is_err());
        assert!(check_restricted_upload_file(&session, "script.ps1").is_err());
        assert!(check_restricted_upload_file(&session, "setup.msi").is_err());
        assert!(check_restricted_upload_file(&session, "manual.chm").is_err());
        assert!(check_restricted_upload_file(&session, "bao_cao_2026.pdf").is_ok());
        assert_eq!(
            sanitize_upload_filename(" bad/name:1*.txt "),
            "bad_name_1_.txt"
        );
    }

    #[test]
    fn build_get_server_info_query_signs_and_parses_3mb_chunk() {
        let srv_info = json!({
            "setttings": {
                "features": {
                    "sharefile": {
                        "chunk_size_file": 3_145_728,
                        "max_size_share_file_v3": 1024,
                        "restricted_ext_file": ["exe", "msi", "chm"]
                    }
                }
            }
        });
        let (exts, chunk_size, max_bytes) = parse_sharefile_session_config(&srv_info);
        assert_eq!(exts, vec!["exe", "msi", "chm"]);
        assert_eq!(chunk_size, 3_145_728);
        assert_eq!(max_bytes, 1024 * 1024 * 1024);

        let mut sess = SessionInfo {
            uid: "1".to_string(),
            dkey: String::new(),
            display_name: "U".to_string(),
            phone_number: String::new(),
            self_avatar_url: String::new(),
            send2me_id: String::new(),
            imei: "imei-test".to_string(),
            zpw_sek: "sek".to_string(),
            zpw_enk: String::new(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
            api_type: API_TYPE,
            sharefile_restricted_exts: exts,
            sharefile_chunk_size: chunk_size,
            sharefile_max_bytes: max_bytes,
        };
        assert_eq!(sess.upload_chunk_size(), 3_145_728);
        assert_eq!(sess.max_file_size_bytes(), 1024 * 1024 * 1024);
        assert!(sess.is_restricted_file_ext("msi"));
        assert!(sess.is_restricted_file_ext("chm"));
        sess.sharefile_chunk_size = 0;
        assert_eq!(sess.upload_chunk_size(), 256_000);

        let mut q = build_get_server_info_query("imei-test", 30);
        assert_eq!(q.get("imei").map(String::as_str), Some("imei-test"));
        assert_eq!(q.get("type").map(String::as_str), Some("30"));
        assert_eq!(q.get("computer_name").map(String::as_str), Some("Web"));
        let signkey = q.remove("signkey").expect("signkey must be inserted");
        assert_eq!(signkey.len(), 32);
        assert!(signkey.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(signkey, get_sign_key("getserverinfo", &q));
    }

    #[test]
    fn parse_asyncfile_chunk_response_classifies_112_as_retryable() {
        let enk = B64.encode([9u8; 32]);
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
            api_type: API_TYPE,
            sharefile_restricted_exts: Vec::new(),
            sharefile_chunk_size: 0,
            sharefile_max_bytes: 0,
        };

        let inner_112 = json!({
            "error_code": 112,
            "error_message": "Lỗi không xác định"
        });
        let outer_112 = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &inner_112.to_string()).unwrap()
        });
        let err_112 = parse_asyncfile_chunk_response(&session, &outer_112.to_string())
            .err()
            .expect("112 must fail chunk parse");
        assert_eq!(err_112.kind, AsyncChunkErrKind::RetryableServer112);
        assert_eq!(err_112.inner_code, Some(112));
        assert!(err_112.message.contains("112"));

        let inner_212 = json!({
            "error_code": 212,
            "error_message": "File too large"
        });
        let outer_212 = json!({
            "error_code": 0,
            "data": session_encode_aes(&enk, &inner_212.to_string()).unwrap()
        });
        let err_212 = parse_asyncfile_chunk_response(&session, &outer_212.to_string())
            .err()
            .expect("212 must fail chunk parse");
        assert_eq!(err_212.kind, AsyncChunkErrKind::Fatal);
        assert_eq!(err_212.inner_code, Some(212));
    }

    #[test]
    fn clean_peer_id_strips_prefix_for_group_and_dm() {
        assert_eq!(
            clean_peer_id("u1489622425651396917", false),
            "1489622425651396917"
        );
        assert_eq!(
            clean_peer_id(" 1489622425651396917 ", false),
            "1489622425651396917"
        );
        assert_eq!(
            clean_peer_id("g4762849326646832442", true),
            "4762849326646832442"
        );
        assert_eq!(clean_peer_id("g123", false), "g123");
    }

    #[test]
    fn pinned_messages_265_is_treated_as_up_to_date() {
        let dec_265 = json!({
            "error_code": 265,
            "error_message": "Your data is up to date"
        });
        assert_eq!(
            parse_pinned_fetch_outcome("g555", &dec_265, true, 42).unwrap(),
            PinnedFetchOutcome::UpToDate { board_version: 42 }
        );

        let dec_265_newer = json!({
            "error_code": 265,
            "error_message": "Your data is up to date",
            "data": { "version": 49 }
        });
        assert_eq!(
            parse_pinned_fetch_outcome("g555", &dec_265_newer, true, 42).unwrap(),
            PinnedFetchOutcome::UpToDate { board_version: 49 }
        );

        let dec_empty = json!({
            "error_code": 0,
            "data": { "items": [], "version": 0 }
        });
        assert_eq!(
            parse_pinned_fetch_outcome("g555", &dec_empty, true, 0).unwrap(),
            PinnedFetchOutcome::Updated {
                items: Vec::new(),
                board_version: 0
            }
        );
    }

    #[test]
    fn prepare_photo_upload_payload_keeps_small_and_compresses_oversized_images() {
        // 1. Empty payload rejected
        assert!(prepare_photo_upload_payload("empty.png", Vec::new(), 10, 10).is_err());

        // 2. Small 16x16 PNG passes through untouched
        let small_img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            16,
            16,
            image::Rgba([20, 120, 220, 255]),
        ));
        let mut small_png = Vec::new();
        small_img
            .write_to(&mut Cursor::new(&mut small_png), ImageFormat::Png)
            .unwrap();
        let (out_name, out_bytes, out_w, out_h) =
            prepare_photo_upload_payload("snap.png", small_png.clone(), 16, 16).unwrap();
        assert_eq!(out_name, "snap.png");
        assert_eq!(out_bytes, small_png);
        assert_eq!((out_w, out_h), (16, 16));

        // 3. Oversized 3000x1500 RGBA PNG resized to <=2560x2560 and re-encoded as JPEG
        let big_img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            3000,
            1500,
            image::Rgba([40, 80, 160, 180]),
        ));
        let mut big_png = Vec::new();
        big_img
            .write_to(&mut Cursor::new(&mut big_png), ImageFormat::Png)
            .unwrap();
        let (jpg_name, jpg_bytes, jpg_w, jpg_h) =
            prepare_photo_upload_payload("clipboard.png", big_png, 3000, 1500).unwrap();
        assert_eq!(jpg_name, "clipboard.jpg");
        assert_eq!((jpg_w, jpg_h), (2560, 1280));
        assert!(jpg_bytes.len() <= PHOTO_COMPRESS_TARGET_BYTES);
        assert_eq!(&jpg_bytes[..3], &[0xFF, 0xD8, 0xFF]);
        let decoded = decode_image_bytes(&jpg_bytes).expect("output JPEG must decode");
        assert_eq!((decoded.width(), decoded.height()), (2560, 1280));

        // 4. Small GIF preserved untouched
        let gif_img = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(
            2,
            2,
            image::Rgba([255, 0, 0, 255]),
        ));
        let mut gif_bytes = Vec::new();
        gif_img
            .write_to(&mut Cursor::new(&mut gif_bytes), ImageFormat::Gif)
            .unwrap();
        let (gif_name, out_gif, gw, gh) =
            prepare_photo_upload_payload("anim.gif", gif_bytes.clone(), 2, 2).unwrap();
        assert_eq!(gif_name, "anim.gif");
        assert_eq!(out_gif, gif_bytes);
        assert_eq!((gw, gh), (2, 2));
    }

    #[test]
    fn http_retry_and_error_formatting_helpers_hide_urls_and_classify_statuses() {
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            reqwest::StatusCode::GATEWAY_TIMEOUT,
        ] {
            assert!(is_retryable_http_status(status), "expected retryable: {status}");
        }
        for status in [
            reqwest::StatusCode::BAD_REQUEST,
            reqwest::StatusCode::UNAUTHORIZED,
            reqwest::StatusCode::FORBIDDEN,
            reqwest::StatusCode::NOT_FOUND,
        ] {
            assert!(
                !is_retryable_http_status(status),
                "expected non-retryable: {status}"
            );
        }

        let stripped = strip_http_urls_from_text(
            "error sending request for url (https://secret.example/api/message/photo?params=TOP_SECRET_PARAM): reset",
        );
        assert!(!stripped.contains("TOP_SECRET_PARAM"));
        assert!(!stripped.contains("https://"));
        assert!(stripped.contains("<url>"));

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(2))
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let secret_url =
                format!("http://127.0.0.1:{port}/api/message/photo?params=TOP_SECRET_PARAM");
            client
                .post(&secret_url)
                .body("test")
                .send()
                .await
                .expect_err("closed loopback port must error")
        });

        let user_msg = format_user_http_error("Tải ảnh", &err);
        assert!(user_msg.contains("Tải ảnh"));
        assert!(!user_msg.contains("127.0.0.1"));
        assert!(!user_msg.contains("TOP_SECRET_PARAM"));
        assert!(!user_msg.contains("http://"));

        let cause = reqwest_error_cause_chain(&err);
        assert!(!cause.is_empty());
        assert!(!cause.contains("TOP_SECRET_PARAM"));
        assert!(!cause.contains("http://"));
    }
}
