//! Async Zalo 26.11.20.3672 protocol worker:
//! - QR login & session restore (`getLoginInfo` + `send2me_id`)
//! - Self profile (`/api/social/profile/me-v2`)
//! - Friends, Groups, Cloud của tôi (`send2me_id`), Pinned chats (`/api/pinconvers/list`),
//!   Unread marks (`/api/conv/getUnreadMark`), Preload Last Messages (`/api/preloadconvers/get-last-msgs`),
//!   Unknown profile resolution (`/api/social/friend/getprofiles/v2`),
//!   Cloud recent history (`/api/cm/getrecentv2`)
//! - Send text, photo (`/api/message/photo`, `/api/group/sendpt`), file (`/api/message/sharefile_full`),
//!   quote/reply, reaction, undo/recall, typing, and seen status
//! - WebSocket realtime + `qCmds` & `ctrl_qCmds` offline queue pull + OS notification events

use crate::config::{
    ws_cmd, ws_sub, API_TYPE, API_VERSION, AUTH_DOMAIN, DEFAULT_CHAT_DOMAIN,
    DEFAULT_CONVERSATION_DOMAIN, DEFAULT_FILE_DOMAIN, DEFAULT_GROUP_CLOUD_DOMAIN,
    DEFAULT_GROUP_DOMAIN, DEFAULT_PROFILE_DOMAIN, DEFAULT_REACTION_DOMAIN,
    DEFAULT_STICKER_DOMAIN, USER_AGENT,
};
use crate::crypto::{
    random_hex, session_decode_aes, session_encode_aes, ws_build_frame,
    ws_decrypt_and_decompress, ws_parse_header, ParamsEncryptor,
};
use crate::models::{
    AppEvent, AuthPhase, ChatMessage, Conversation, QrData, SessionInfo, StickerItem, UiCommand,
    WsStatus,
};
use crate::storage::Storage;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use image::{imageops::FilterType, DynamicImage, ImageBuffer, ImageFormat, Luma};
use md5::{Digest, Md5};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use qrcode::{Color as QrColor, QrCode};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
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
    let safe_name = filename.replace('"', "_");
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

fn append_log_file(line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file_path())
    {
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

fn format_duration_ms(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let total_secs = if ms > 1000 { ms / 1000 } else { ms };
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

fn format_file_size(bytes: u64) -> String {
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

struct WorkerCtx {
    http: reqwest::Client,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    imei: String,
    session: Option<SessionInfo>,
    qr_cancel: Option<oneshot::Sender<()>>,
    ws_cancel: Option<oneshot::Sender<()>>,
    ws_repull_tx: Option<mpsc::UnboundedSender<()>>,
    img_sem: Arc<Semaphore>,
    img_inflight: Arc<Mutex<HashSet<String>>>,
    sticker_cache: HashMap<i64, StickerItem>,
}

impl WorkerCtx {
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

    let mut client_builder = reqwest::Client::builder()
        .default_headers(headers)
        .cookie_store(true)
        .timeout(Duration::from_secs(60));
    if let Ok(cert_path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&cert_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                client_builder = client_builder.add_root_certificate(cert);
            }
        }
    }
    let http = client_builder.build().expect("reqwest client build");

    let _ = std::fs::write(log_file_path(), "");

    let mut ctx = WorkerCtx {
        http,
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
                    UiCommand::RefreshConversations => {
                        if let Some(sess) = ctx.session.clone() {
                            sync_all_data(&mut ctx, &sess, &internal_tx).await;
                            if let Some(tx) = &ctx.ws_repull_tx {
                                let _ = tx.send(());
                            }
                        }
                    }
                    UiCommand::LoadConversationHistory { conv_id, peer_id, is_group } => {
                        if let Ok(st) = ctx.storage.lock() {
                            let _ = st.clear_unread(&conv_id);
                            if let Ok(msgs) = st.load_messages(&conv_id, 200) {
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
                            let is_cloud = is_group || (!sess.send2me_id.is_empty() && peer_id == sess.send2me_id);
                            if is_cloud {
                                let is_oa = !is_group;
                                let http = ctx.http.clone();
                                let storage = ctx.storage.clone();
                                let event_tx = ctx.event_tx.clone();
                                let repaint = ctx.repaint.clone();
                                tokio::spawn(async move {
                                    match fetch_cloud_recent(&http, &sess, &conv_id, &peer_id, is_group, is_oa).await {
                                        Ok(msgs) if !msgs.is_empty() => {
                                            if let Ok(st) = storage.lock() {
                                                for m in &msgs {
                                                    let _ = st.insert_message(m);
                                                }
                                                if let Some(last) = msgs.last() {
                                                    let fallback_name = if last.sender_name.is_empty() { peer_id.clone() } else { last.sender_name.clone() };
                                                    let _ = st.update_conversation_preview(
                                                        &conv_id,
                                                        &peer_id,
                                                        &fallback_name,
                                                        is_group,
                                                        &last.content,
                                                        last.timestamp_ms,
                                                        0,
                                                    );
                                                }
                                                if let Ok(merged) = st.load_messages(&conv_id, 200) {
                                                    let _ = event_tx.send(AppEvent::MessagesLoaded { conv_id: conv_id.clone(), messages: merged });
                                                    (repaint)();
                                                }
                                            }
                                            emit_log(&event_tx, &repaint, format!("[SYNC] Cloud loaded {} msgs for {}", msgs.len(), conv_id));
                                        }
                                        Ok(_) => {}
                                        Err(e) => {
                                            emit_log(&event_tx, &repaint, format!("[SYNC] Cloud recent ({conv_id}): {e}"));
                                        }
                                    }
                                });
                            }
                        }
                    }
                    UiCommand::FetchImage { url, is_avatar } => {
                        spawn_image_fetch(&ctx, url, is_avatar);
                    }
                    UiCommand::SendMessage { conv_id, peer_id, is_group, text } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_message(&ctx, &sess, conv_id, peer_id, is_group, text).await;
                        }
                    }
                    UiCommand::SendPhotoBytes { conv_id, peer_id, is_group, filename, bytes, width, height, caption } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_photo(&ctx, &sess, conv_id, peer_id, is_group, filename, bytes, width, height, caption).await;
                        }
                    }
                    UiCommand::SendFilePath { conv_id, peer_id, is_group, path } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_file(&ctx, &sess, conv_id, peer_id, is_group, path).await;
                        }
                    }
                    UiCommand::LoadStickerPack { cate_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_load_sticker_pack(&mut ctx, &sess, cate_id).await;
                        }
                    }
                    UiCommand::SendSticker { conv_id, peer_id, is_group, sticker_id, cate_id, stype, preview_url } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_sticker(&ctx, &sess, conv_id, peer_id, is_group, sticker_id, cate_id, stype, preview_url).await;
                        }
                    }
                    UiCommand::SendQuote { conv_id, peer_id, is_group, text, target } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_quote(&ctx, &sess, conv_id, peer_id, is_group, text, target).await;
                        }
                    }
                    UiCommand::SendReaction { conv_id, peer_id, is_group, msg_id, cli_msg_id, msg_type, r_icon, r_type } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_send_reaction(&ctx, &sess, conv_id, peer_id, is_group, msg_id, cli_msg_id, msg_type, r_icon, r_type).await;
                        }
                    }
                    UiCommand::UndoMessage { conv_id, peer_id, is_group, msg_id, cli_msg_id } => {
                        if let Some(sess) = ctx.session.clone() {
                            handle_undo_message(&ctx, &sess, conv_id, peer_id, is_group, msg_id, cli_msg_id).await;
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
                    UiCommand::SendSeen { conv_id: _, peer_id, is_group, msg_id, cli_msg_id, sender_id, msg_type } => {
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
                            if let Ok(msgs) = st.load_messages(&conv_id, 200) {
                                ctx.emit(AppEvent::MessagesLoaded { conv_id, messages: msgs });
                            }
                        }
                    }
                    UiCommand::Logout => {
                        ctx.cancel_qr();
                        ctx.cancel_ws();
                        ctx.session = None;
                        if let Ok(st) = ctx.storage.lock() {
                            let _ = st.remove_kv("zpw_sek");
                            let _ = st.remove_kv("self_avatar_url");
                        }
                        ctx.emit(AppEvent::WsStatusChanged(WsStatus::Disconnected));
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
                            resolve_unknown_profiles(&ctx, &sess, uids).await;
                        }
                    }
                    InternalMsg::UnknownGroupsDiscovered(gids) => {
                        if let Some(sess) = ctx.session.clone() {
                            resolve_unknown_groups(&ctx, &sess, gids).await;
                        }
                    }
                    InternalMsg::StickersDiscovered(stickers) => {
                        if let Some(sess) = ctx.session.clone() {
                            resolve_stickers_detail(&mut ctx, &sess, stickers).await;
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
}

fn spawn_image_fetch(ctx: &WorkerCtx, url: String, is_avatar: bool) {
    let clean = url.trim().to_string();
    let (http_url, _, _) = parse_sprite_meta(&clean);
    if http_url.is_empty() || (!http_url.starts_with("http://") && !http_url.starts_with("https://")) {
        return;
    }
    let key = format!("{}:{}", if is_avatar { "avt" } else { "med" }, clean);
    {
        let Ok(mut set) = ctx.img_inflight.lock() else { return };
        if !set.insert(key.clone()) {
            return;
        }
    }

    let http = ctx.http.clone();
    let sem = ctx.img_sem.clone();
    let event_tx = ctx.event_tx.clone();
    let repaint = ctx.repaint.clone();
    let inflight = ctx.img_inflight.clone();

    tokio::spawn(async move {
        let _permit = sem.acquire_owned().await;
        match load_or_fetch_image(&http, &clean, is_avatar).await {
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
                let _ = event_tx.send(AppEvent::ImageFailed { url: clean.clone() });
                (repaint)();
            }
        }
        if let Ok(mut set) = inflight.lock() {
            set.remove(&key);
        }
    });
}

async fn load_or_fetch_image(
    http: &reqwest::Client,
    url: &str,
    is_avatar: bool,
) -> Result<(usize, usize, Vec<u8>), String> {
    let (http_url, frames, _) = parse_sprite_meta(url);
    let cache_dir = Storage::data_dir().join("avatars");
    let hash = format!("{:x}", Md5::digest(url.as_bytes()));
    let suffix = if is_avatar {
        "a64"
    } else if frames > 1 {
        "sp"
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
            if raw_bin.len() == 8 + w * h * 4 {
                return Ok((w, h, raw_bin[8..].to_vec()));
            }
        }
    }

    let resp = http
        .get(http_url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("img http err: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("img HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| format!("img read err: {e}"))?;
    let dyn_img = image::load_from_memory(&bytes).map_err(|e| format!("img decode err: {e}"))?;

    let (w, h, rgba) = if is_avatar {
        make_circular_avatar_rgba(dyn_img, 64)
    } else if frames > 1 {
        resize_sprite_rgba(dyn_img, frames)
    } else {
        resize_media_rgba(dyn_img, 260)
    };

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

    if let Ok(st) = ctx.storage.lock() {
        let _ = st.set_kv("zpw_sek", &session.zpw_sek);
        let _ = st.set_kv("uid", &session.uid);
        if !session.display_name.is_empty() && session.display_name != session.uid {
            let _ = st.set_kv("display_name", &session.display_name);
        }
        if !session.send2me_id.is_empty() {
            let _ = st.set_kv("send2me_id", &session.send2me_id);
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
        spawn_image_fetch(ctx, session.self_avatar_url.clone(), true);
    }

    ctx.session = Some(session.clone());

    sync_all_data(ctx, &session, internal_tx).await;

    let (ws_cancel_tx, ws_cancel_rx) = oneshot::channel();
    ctx.ws_cancel = Some(ws_cancel_tx);
    let (ws_repull_tx, ws_repull_rx) = mpsc::unbounded_channel();
    ctx.ws_repull_tx = Some(ws_repull_tx);

    let ws_session = ctx.session.clone().unwrap_or(session);
    let ws_storage = ctx.storage.clone();
    let ws_event_tx = ctx.event_tx.clone();
    let ws_repaint = ctx.repaint.clone();
    let ws_itx = internal_tx.clone();

    tokio::spawn(async move {
        run_ws_loop(ws_session, ws_storage, ws_event_tx, ws_repaint, ws_itx, ws_cancel_rx, ws_repull_rx).await;
    });
}

async fn sync_all_data(
    ctx: &mut WorkerCtx,
    session: &SessionInfo,
    internal_tx: &mpsc::UnboundedSender<InternalMsg>,
) {
    ctx.emit(AppEvent::SyncStatusChanged("Đang đồng bộ hồ sơ & hội thoại...".to_string()));

    // 1. Self profile (/api/social/profile/me-v2)
    match fetch_self_profile(&ctx.http, session).await {
        Ok((name, avatar_url)) => {
            ctx.log(format!("[SYNC] Self profile loaded: name='{name}', has_avt={}", !avatar_url.is_empty()));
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
                spawn_image_fetch(ctx, avatar_url, true);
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
            all_convs.extend(friends);
        }
        Err(e) => ctx.log(format!("[SYNC] Friends fetch error: {e}")),
    }

    match fetch_groups(&ctx.http, session).await {
        Ok(groups) => {
            ctx.log(format!("[SYNC] Loaded {} groups", groups.len()));
            all_convs.extend(groups);
        }
        Err(e) => ctx.log(format!("[SYNC] Groups fetch error: {e}")),
    }

    if !all_convs.is_empty() {
        if let Ok(mut st) = ctx.storage.lock() {
            let _ = st.upsert_conversations(&all_convs);
        }
    }

    // 3. Pinned conversations (/api/pinconvers/list)
    match fetch_pinned_conversations(&ctx.http, session).await {
        Ok(pinned) => {
            ctx.log(format!("[SYNC] Pinned conversations: {}", pinned.len()));
            if let Ok(mut st) = ctx.storage.lock() {
                let _ = st.set_pinned_conversations(&pinned);
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Pinned list error: {e}")),
    }

    // 4. Unread marks (/api/conv/getUnreadMark)
    match fetch_unread_marks(&ctx.http, session).await {
        Ok(unreads) => {
            ctx.log(format!("[SYNC] Unread marks: {}", unreads.len()));
            if let Ok(st) = ctx.storage.lock() {
                st.set_unread_marks(&unreads);
            }
        }
        Err(e) => ctx.log(format!("[SYNC] Unread marks error: {e}")),
    }

    // 5. My Cloud cloud recent history (send2me_id)
    if !session.send2me_id.is_empty() {
        match fetch_cloud_recent(&ctx.http, session, &session.send2me_id, &session.send2me_id, false, true).await {
            Ok(cloud_msgs) => {
                ctx.log(format!("[SYNC] Cloud của tôi loaded {} msgs", cloud_msgs.len()));
                if !cloud_msgs.is_empty() {
                    if let Ok(st) = ctx.storage.lock() {
                        for m in &cloud_msgs {
                            let _ = st.insert_message(m);
                        }
                        if let Some(last) = cloud_msgs.last() {
                            let _ = st.update_conversation_preview(
                                &session.send2me_id,
                                &session.send2me_id,
                                "Cloud của tôi",
                                false,
                                &last.content,
                                last.timestamp_ms,
                                0,
                            );
                        }
                        if let Ok(loaded) = st.load_messages(&session.send2me_id, 200) {
                            ctx.emit(AppEvent::MessagesLoaded {
                                conv_id: session.send2me_id.clone(),
                                messages: loaded,
                            });
                        }
                    }
                }
            }
            Err(e) => ctx.log(format!("[SYNC] Cloud của tôi error: {e}")),
        }
    }

    let convs_for_preload = ctx
        .storage
        .lock()
        .ok()
        .and_then(|st| st.load_conversations().ok())
        .unwrap_or_else(|| all_convs.clone());

    // 6. Preload last messages across recent conversations (/api/preloadconvers/get-last-msgs)
    match fetch_last_messages_preview(&ctx.http, session, &convs_for_preload, &ctx.event_tx, &ctx.repaint).await {
        Ok((preloaded, sticker_refs, clear_unreads)) => {
            ctx.log(format!("[SYNC] Preloaded {} recent messages", preloaded.len()));
            let mut touched_convs = HashSet::new();
            let mut unknown_uids = Vec::new();
            let mut unknown_gids = Vec::new();
            if let Ok(st) = ctx.storage.lock() {
                for (cid, pid, is_grp) in clear_unreads {
                    st.ensure_conversation_stub(&cid, &pid, is_grp);
                    if let Some(existing) = st.get_conversation(&cid) {
                        if existing.name == existing.peer_id || existing.avatar_url.is_empty() {
                            if is_grp {
                                unknown_gids.push(pid);
                            } else {
                                unknown_uids.push(pid);
                            }
                        }
                    }
                }
                for mut m in preloaded {
                    if !m.is_self && m.sender_name.is_empty() && !m.sender_id.is_empty() {
                        if let Some(sender_conv) = st.get_conversation(&m.sender_id) {
                            if !sender_conv.name.is_empty() && sender_conv.name != sender_conv.peer_id {
                                m.sender_name = sender_conv.name;
                            }
                        }
                    }
                    let _ = st.insert_message(&m);
                    let is_group = m.conv_id.starts_with('g');
                    let peer_id = m.conv_id.trim_start_matches('g').to_string();
                    let fallback_name = if !is_group && !m.is_self && !m.sender_name.is_empty() {
                        m.sender_name.clone()
                    } else {
                        peer_id.clone()
                    };
                    let _ = st.update_conversation_preview(
                        &m.conv_id,
                        &peer_id,
                        &fallback_name,
                        is_group,
                        &m.content,
                        m.timestamp_ms,
                        0,
                    );
                    if is_group {
                        if let Some(existing) = st.get_conversation(&m.conv_id) {
                            if existing.name == existing.peer_id || existing.avatar_url.is_empty() {
                                unknown_gids.push(existing.peer_id);
                            }
                        } else {
                            unknown_gids.push(peer_id);
                        }
                    } else if let Some(existing) = st.get_conversation(&m.conv_id) {
                        if existing.name == existing.peer_id || existing.avatar_url.is_empty() {
                            unknown_uids.push(existing.peer_id);
                        }
                    } else {
                        unknown_uids.push(peer_id);
                    }
                    touched_convs.insert(m.conv_id.clone());
                }
                st.reconcile_conversation_timestamps();
                for cid in touched_convs {
                    if let Ok(msgs) = st.load_messages(&cid, 200) {
                        ctx.emit(AppEvent::MessagesLoaded { conv_id: cid, messages: msgs });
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
        }
        Err(e) => ctx.log(format!("[SYNC] Preload last-msgs error: {e}")),
    }

    if let Ok(st) = ctx.storage.lock() {
        st.reconcile_conversation_timestamps();
        if let Ok(merged) = st.load_conversations() {
            let mut missing_groups = Vec::new();
            for c in &merged {
                if c.is_group && (c.name == c.peer_id || c.avatar_url.is_empty()) {
                    missing_groups.push(c.peer_id.clone());
                }
            }
            if !missing_groups.is_empty() {
                let _ = internal_tx.send(InternalMsg::UnknownGroupsDiscovered(missing_groups));
            }
            for c in merged.iter().take(25) {
                if !c.avatar_url.is_empty() {
                    spawn_image_fetch(ctx, c.avatar_url.clone(), true);
                }
            }
            ctx.emit(AppEvent::ConversationsLoaded(merged));
        }
    }

    ctx.emit(AppEvent::SyncStatusChanged("Đã đồng bộ xong".to_string()));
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
            let s = val_to_str(x);
            if !s.is_empty() {
                ids.push(s);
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
            if !raw.is_empty() && raw != "0" {
                ids.push(raw);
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

pub fn parse_clear_unreads_threads(dec_val: &Value) -> Vec<(String, String, bool)> {
    let root = dec_val.get("data").unwrap_or(dec_val);
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(arr) = root.get("clearUnreads").and_then(|v| v.as_array()) {
        for item in arr {
            let id_to = item.get("idTo").map(val_to_str).unwrap_or_default();
            if id_to.is_empty() || id_to == "0" {
                continue;
            }
            let explicit_group = item.get("isGroup").and_then(val_to_i64).unwrap_or(0) != 0;
            let is_group = explicit_group || id_to.starts_with('g');
            let peer_id = id_to.trim_start_matches('g').to_string();
            let conv_id = if is_group {
                format!("g{peer_id}")
            } else {
                peer_id.clone()
            };
            if seen.insert(conv_id.clone()) {
                out.push((conv_id, peer_id, is_group));
            }
        }
    }
    out
}

async fn fetch_last_messages_preview(
    http: &reqwest::Client,
    session: &SessionInfo,
    convs: &[Conversation],
    event_tx: &mpsc::UnboundedSender<AppEvent>,
    repaint: &Arc<dyn Fn() + Send + Sync>,
) -> Result<(Vec<ChatMessage>, Vec<(String, String, i64)>, Vec<(String, String, bool)>), String> {
    let domain = session.domain_for("conversation", DEFAULT_CONVERSATION_DOMAIN);
    let mut thread_map = serde_json::Map::new();
    for c in convs.iter().take(100) {
        let key = if c.is_group {
            format!("{}_1", c.peer_id)
        } else {
            format!("{}_0", c.peer_id)
        };
        thread_map.insert(key, json!("0"));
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

    let clear_unreads = parse_clear_unreads_threads(&dec_val);
    let (msgs, sticker_refs) = extract_messages_from_envelope_with_meta(&dec_val, &session.uid, false);
    if msgs.is_empty() {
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

async fn fetch_cloud_recent(
    http: &reqwest::Client,
    session: &SessionInfo,
    conv_id: &str,
    peer_id: &str,
    is_group: bool,
    is_oa: bool,
) -> Result<Vec<ChatMessage>, String> {
    let domain = session.domain_for("group_cloud_message", DEFAULT_GROUP_CLOUD_DOMAIN);
    let clean_id = peer_id.trim_start_matches('g');
    let mut payload = json!({
        "groupId": clean_id,
        "globalMsgId": "0",
        "count": 50,
        "msgIds": [],
        "imei": session.imei,
        "src": -1
    });
    if is_oa {
        payload["isOA"] = json!(1);
    }
    let enc = session_encode_aes(&session.zpw_enk, &payload.to_string())?;
    let url = format!("{domain}/api/cm/getrecentv2");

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
        .map_err(|e| format!("getrecentv2 HTTP err: {e}"))?;

    let body = resp.text().await.map_err(|e| format!("getrecentv2 read err: {e}"))?;
    let root: Value =
        serde_json::from_str(&body).map_err(|e| format!("getrecentv2 JSON err: {e}"))?;
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec == 604 {
        return Ok(Vec::new());
    }
    if ec != 0 {
        return Err(format!("getrecentv2 error_code={ec}"));
    }

    let dec_val = match root.get("data") {
        Some(Value::String(s)) => {
            let dec = session_decode_aes(&session.zpw_enk, s)?;
            serde_json::from_str::<Value>(&dec)
                .map_err(|e| format!("getrecentv2 decrypt JSON err: {e}"))?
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

async fn resolve_unknown_profiles(ctx: &WorkerCtx, session: &SessionInfo, uids: Vec<String>) {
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
        let Ok(resp) = ctx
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
                        .unwrap_or("")
                        .to_string();
                    if name.is_empty() && avatar.is_empty() {
                        continue;
                    }
                    if let Ok(st) = ctx.storage.lock() {
                        let _ = st.update_conversation_profile(uid, uid, false, &name, &avatar);
                        if let Some(updated) = st.get_conversation(uid) {
                            ctx.emit(AppEvent::ConversationUpdated(updated));
                        }
                    }
                    if !avatar.is_empty() {
                        spawn_image_fetch(ctx, avatar, true);
                    }
                }
            }
        }
    }
}

async fn resolve_unknown_groups(ctx: &WorkerCtx, session: &SessionInfo, gids: Vec<String>) {
    let domain = session.domain_for("group", DEFAULT_GROUP_DOMAIN);
    let url = format!("{domain}/api/group/getgi/v2");

    for raw_gid in gids.into_iter().take(25) {
        let gid = raw_gid.trim_start_matches('g').to_string();
        if gid.is_empty() {
            continue;
        }
        let payload = json!({
            "grid": gid,
            "avatar_size": 120,
            "member_avatar_size": 120,
            "mpage": 1,
            "mcount": 100,
            "imei": session.imei
        });
        let Ok(enc) = session_encode_aes(&session.zpw_enk, &payload.to_string()) else {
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
        let g = dec_val.get("data").unwrap_or(&dec_val);
        let name = g
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let avatar = g
            .get("avt")
            .or_else(|| g.get("fullAvt"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if name.is_empty() && avatar.is_empty() {
            continue;
        }
        let conv_id = format!("g{gid}");
        ctx.log(format!("[SYNC] Resolved group {conv_id} -> '{name}'"));
        if let Ok(st) = ctx.storage.lock() {
            let _ = st.update_conversation_profile(&conv_id, &gid, true, &name, &avatar);
            if let Some(updated) = st.get_conversation(&conv_id) {
                ctx.emit(AppEvent::ConversationUpdated(updated));
            }
        }
        if !avatar.is_empty() {
            spawn_image_fetch(ctx, avatar, true);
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
        if sid <= 0 || !seen.insert((conv_id.clone(), msg_id.clone(), sid)) {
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
        spawn_image_fetch(ctx, resolved_url, false);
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
    let body = resp.text().await.unwrap_or_default();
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

async fn handle_send_message(
    ctx: &WorkerCtx,
    session: &SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    text: String,
) {
    let client_id = now_ms();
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

    match post_form_encrypted(&ctx.http, session, &url, &payload).await {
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
            if let Ok(st) = ctx.storage.lock() {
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
            ctx.log(format!("[MSG] Sent text to {conv_id} (msg_id={})", msg.msg_id));
            ctx.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            ctx.log(format!("[MSG] Send failed: {error}"));
            ctx.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_photo(
    ctx: &WorkerCtx,
    session: &SessionInfo,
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
            ctx.emit(AppEvent::SendFailed { conv_id, error });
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

    let resp = match ctx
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
            ctx.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("Photo upload HTTP err: {e}"),
            });
            return;
        }
    };

    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            ctx.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("Photo resp JSON err ({e}): {body}"),
            });
            return;
        }
    };
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("Upload failed");
        ctx.emit(AppEvent::SendFailed {
            conv_id,
            error: format!("Photo upload error_code={ec}: {em}"),
        });
        return;
    }

    let dec = decode_inner_envelope(session, &root);
    let d = dec.get("data").unwrap_or(&dec);
    let msg_id = d
        .get("msgId")
        .or_else(|| d.get("photoId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-photo-{client_id}"));
    let thumb_url = d
        .get("thumbUrl")
        .or_else(|| d.get("thumb"))
        .or_else(|| d.get("normalUrl"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let file_url = d
        .get("normalUrl")
        .or_else(|| d.get("hdUrl"))
        .or_else(|| d.get("finishedUrl"))
        .and_then(|v| v.as_str())
        .unwrap_or(&thumb_url)
        .to_string();

    // Also render instant local preview even if server doesn't return thumbUrl immediately.
    let preview_key = if !thumb_url.is_empty() {
        thumb_url.clone()
    } else {
        format!("local://photo/{msg_id}")
    };
    if let Ok(dyn_img) = image::load_from_memory(&bytes) {
        let (pw, ph, rgba) = resize_media_rgba(dyn_img, 260);
        ctx.emit(AppEvent::ImageReady {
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

    if let Ok(st) = ctx.storage.lock() {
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
    ctx.log(format!("[MEDIA] Photo sent to {conv_id} (msg_id={})", msg.msg_id));
    ctx.emit(AppEvent::MessageSent(msg));
}

async fn handle_send_file(
    ctx: &WorkerCtx,
    session: &SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    path: PathBuf,
) {
    let filename = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "file.bin".to_string());
    let bytes = match tokio::task::spawn_blocking(move || std::fs::read(&path))
        .await
        .unwrap_or(Err(std::io::Error::other("join")))
    {
        Ok(b) => b,
        Err(e) => {
            ctx.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("Không đọc được file: {e}"),
            });
            return;
        }
    };
    if bytes.len() > 100 * 1024 * 1024 {
        ctx.emit(AppEvent::SendFailed {
            conv_id,
            error: "File vượt giới hạn 100 MB cho sharefile_full".to_string(),
        });
        return;
    }

    let client_id = now_ms();
    let domain = session.domain_for("file", DEFAULT_FILE_DOMAIN);
    let (path_ep, msg_type_num, payload) = if is_group {
        (
            "/api/group/sharefile_full",
            11,
            json!({ "grid": peer_id, "clientId": client_id.to_string() }),
        )
    } else {
        (
            "/api/message/sharefile_full",
            2,
            json!({ "toid": peer_id, "clientId": client_id.to_string() }),
        )
    };

    let enc = match session_encode_aes(&session.zpw_enk, &payload.to_string()) {
        Ok(s) => s,
        Err(error) => {
            ctx.emit(AppEvent::SendFailed { conv_id, error });
            return;
        }
    };
    let enc_q = utf8_percent_encode(&enc, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{domain}{path_ep}?zpw_ver={API_VERSION}&zpw_type={API_TYPE}&params={enc_q}&type={msg_type_num}"
    );
    let mime = mime_for_filename(&filename);
    let (content_type_hdr, body_bytes) =
        build_multipart_file_body("fileContent", &filename, mime, &bytes);

    let resp = match ctx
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
            ctx.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("File upload HTTP err: {e}"),
            });
            return;
        }
    };
    let body = resp.text().await.unwrap_or_default();
    let root: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            ctx.emit(AppEvent::SendFailed {
                conv_id,
                error: format!("File resp JSON err ({e}): {body}"),
            });
            return;
        }
    };
    let ec = root.get("error_code").and_then(val_to_i64).unwrap_or(-1);
    if ec != 0 {
        let em = root.get("error_message").and_then(|v| v.as_str()).unwrap_or("Upload failed");
        ctx.emit(AppEvent::SendFailed {
            conv_id,
            error: format!("File upload error_code={ec}: {em}"),
        });
        return;
    }

    let dec = decode_inner_envelope(session, &root);
    let d = dec.get("data").unwrap_or(&dec);
    let msg_id = d
        .get("msgId")
        .or_else(|| d.get("fileId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("local-file-{client_id}"));
    let file_url = d
        .get("url")
        .or_else(|| d.get("href"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let size_kb = (bytes.len() as f64) / 1024.0;
    let content = if size_kb >= 1024.0 {
        format!("[File] {filename} ({:.1} MB)", size_kb / 1024.0)
    } else {
        format!("[File] {filename} ({:.0} KB)", size_kb.max(1.0))
    };

    let msg = ChatMessage {
        msg_id,
        cli_msg_id: client_id.to_string(),
        conv_id: conv_id.clone(),
        sender_id: session.uid.clone(),
        sender_name: session.display_name.clone(),
        content: content.clone(),
        thumb_url: String::new(),
        file_url,
        quote_preview: String::new(),
        reactions: String::new(),
        timestamp_ms: client_id,
        is_self: true,
        msg_type: "share.file".to_string(),
    };
    if let Ok(st) = ctx.storage.lock() {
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
    ctx.log(format!("[MEDIA] File '{filename}' sent to {conv_id} (msg_id={})", msg.msg_id));
    ctx.emit(AppEvent::MessageSent(msg));
}

async fn handle_send_quote(
    ctx: &WorkerCtx,
    session: &SessionInfo,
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

    match post_form_encrypted(&ctx.http, session, &url, &payload).await {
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
            if let Ok(st) = ctx.storage.lock() {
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
            ctx.log(format!("[MSG] Quote sent to {conv_id}"));
            ctx.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            ctx.log(format!("[MSG] Quote failed: {error}"));
            ctx.emit(AppEvent::SendFailed { conv_id, error });
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_reaction(
    ctx: &WorkerCtx,
    session: &SessionInfo,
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

    match post_form_encrypted(&ctx.http, session, &url, &payload).await {
        Ok(_) => {
            let emoji = reaction_icon_to_emoji(&r_icon, r_type);
            if let Ok(st) = ctx.storage.lock() {
                if let Some(updated) = st.append_message_reaction(&conv_id, &msg_id, emoji) {
                    ctx.emit(AppEvent::MessageUpdated(updated));
                }
            }
            ctx.log(format!("[REACT] Sent {emoji} to {msg_id}"));
        }
        Err(e) => ctx.log(format!("[REACT] Failed: {e}")),
    }
}

async fn handle_undo_message(
    ctx: &WorkerCtx,
    session: &SessionInfo,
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

    match post_form_encrypted(&ctx.http, session, &url, &payload).await {
        Ok(_) => {
            if let Ok(st) = ctx.storage.lock() {
                if let Some(updated) = st.mark_message_undone(&conv_id, &msg_id) {
                    ctx.emit(AppEvent::MessageUpdated(updated));
                }
            }
            ctx.log(format!("[UNDO] Recalled msg {msg_id}"));
        }
        Err(e) => {
            ctx.log(format!("[UNDO] Failed: {e}"));
            ctx.emit(AppEvent::SendFailed { conv_id, error: format!("Thu hồi lỗi: {e}") });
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
        "chat.photo" => 3,
        "chat.video.msg" => 44,
        "chat.voice" => 31,
        "chat.sticker" => 36,
        "share.file" => 46,
        _ => 1,
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_send_sticker(
    ctx: &WorkerCtx,
    session: &SessionInfo,
    conv_id: String,
    peer_id: String,
    is_group: bool,
    sticker_id: i64,
    cate_id: i64,
    stype: i32,
    preview_url: String,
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

    match post_form_encrypted(&ctx.http, session, &url, &payload).await {
        Ok(dec) => {
            let msg_id = dec
                .get("msgId")
                .or_else(|| dec.get("data").and_then(|d| d.get("msgId")))
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("local-stk-{client_id}"));
            let thumb_url = ctx
                .sticker_cache
                .get(&sticker_id)
                .map(sticker_display_url)
                .unwrap_or_else(|| {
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
            if let Ok(st) = ctx.storage.lock() {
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
            spawn_image_fetch(ctx, thumb_url, false);
            ctx.log(format!("[STICKER] Sent id={sticker_id} to {conv_id}"));
            ctx.emit(AppEvent::MessageSent(msg));
        }
        Err(error) => {
            ctx.log(format!("[STICKER] Send failed: {error}"));
            ctx.emit(AppEvent::SendFailed { conv_id, error });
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

fn build_queue_pull_frames(storage: &Arc<Mutex<Storage>>, queues: &[(u16, u8)]) -> Vec<Vec<u8>> {
    let mut frames = Vec::with_capacity(queues.len());
    for &(qc, qs) in queues {
        let saved_last = storage
            .lock()
            .ok()
            .and_then(|st| st.get_queue_last_id(&format!("{qc}_{qs}")));
        let last_val = saved_last
            .as_deref()
            .and_then(|s| s.parse::<i64>().ok())
            .map(|n| json!(n))
            .unwrap_or_else(|| json!(1));
        let req_body = json!({
            "first": true,
            "reqId": gen_req_id(),
            "lastId": last_val,
            "preIds": []
        })
        .to_string();
        frames.push(ws_build_frame(1, qc, qs, Some(&req_body)));
    }
    frames
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_loop(
    session: SessionInfo,
    storage: Arc<Mutex<Storage>>,
    event_tx: mpsc::UnboundedSender<AppEvent>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    internal_tx: mpsc::UnboundedSender<InternalMsg>,
    mut cancel_rx: oneshot::Receiver<()>,
    mut repull_rx: mpsc::UnboundedReceiver<()>,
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
                attempt = 0;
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
                let mut offline_pages_fetched: HashMap<(u16, u8), usize> = HashMap::new();
                let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
                ping_interval.tick().await;

                loop {
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            let _ = ws_stream.close(None).await;
                            return;
                        }
                        Some(()) = repull_rx.recv() => {
                            if authenticated && !cached_queues.is_empty() {
                                offline_pages_fetched.clear();
                                let frames = build_queue_pull_frames(&storage, &cached_queues);
                                for f in frames {
                                    let _ = ws_stream.send(Message::Binary(f.into())).await;
                                }
                                emit_log(&event_tx, &repaint, "[WS] Re-pulling offline/ctrl queues...");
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
                                    let _ = ws_stream.send(Message::Pong(p)).await;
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
                                            emit_log(
                                                &event_tx,
                                                &repaint,
                                                format!("[WS] AUTHEN rejected (error_code={outer_ec})"),
                                            );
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
                                                    continue;
                                                }
                                            }
                                        }
                                        Some(other) => other.clone(),
                                        None => Value::Null,
                                    };

                                    if cmd == ws_cmd::AUTHEN {
                                        authenticated = true;
                                        emit(AppEvent::WsStatusChanged(WsStatus::Connected));
                                        emit_log(&event_tx, &repaint, "[WS] AUTHEN OK — Realtime active!");

                                        let auth_root = data_field.get("data").unwrap_or(&data_field);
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
                                        let frames = build_queue_pull_frames(&storage, &cached_queues);
                                        for f in frames {
                                            let _ = ws_stream.send(Message::Binary(f.into())).await;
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
                                        if let Some(id_to) = root.get("idTo").map(val_to_str).filter(|s| !s.is_empty() && s != "0") {
                                            clear_ids.push(if is_grp && !id_to.starts_with('g') { format!("g{id_to}") } else { id_to });
                                        }
                                        for (cid, _, _) in parse_clear_unreads_threads(&inner) {
                                            clear_ids.push(cid);
                                        }
                                        if !clear_ids.is_empty() {
                                            if let Ok(st) = storage.lock() {
                                                for cid in clear_ids {
                                                    let _ = st.clear_unread(&cid);
                                                }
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
                                        || cmd == ws_cmd::CTRL_PUSH_CTRL
                                        || cmd == ws_cmd::CTRL_PULL_CTRL;

                                    if is_ctrl {
                                        let meta = process_control_frame(&session, &data_field, &storage, &event_tx, &repaint);
                                        if let Some(last_id) = &meta.last_action_id {
                                            if let Ok(st) = storage.lock() {
                                                let _ = st.set_queue_last_id(&format!("{cmd}_{sub_cmd}"), last_id);
                                            }
                                        }
                                        if meta.more {
                                            let pages = offline_pages_fetched.entry((cmd, sub_cmd)).or_insert(0);
                                            if *pages < 20 {
                                                *pages += 1;
                                                if let Some(last_id) = &meta.last_action_id {
                                                    let next_last = last_id
                                                        .parse::<i64>()
                                                        .map(|n| json!(n))
                                                        .unwrap_or_else(|_| json!(last_id));
                                                    let req_body = json!({
                                                        "first": false,
                                                        "reqId": gen_req_id(),
                                                        "lastId": next_last,
                                                        "preIds": []
                                                    })
                                                    .to_string();
                                                    let f = ws_build_frame(1, cmd, sub_cmd, Some(&req_body));
                                                    let _ = ws_stream.send(Message::Binary(f.into())).await;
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
                                            if let Ok(st) = storage.lock() {
                                                if let Ok(convs) = st.load_conversations() {
                                                    emit(AppEvent::ConversationsLoaded(convs));
                                                }
                                            }
                                            if let Some(last_id) = &meta.last_action_id {
                                                if let Ok(st) = storage.lock() {
                                                    let _ = st.set_queue_last_id(&format!("{cmd}_{sub_cmd}"), last_id);
                                                }
                                            }
                                            if meta.more {
                                                let pages = offline_pages_fetched.entry((cmd, sub_cmd)).or_insert(0);
                                                if *pages < 20 {
                                                    *pages += 1;
                                                    if let Some(last_id) = &meta.last_action_id {
                                                        let next_last = last_id
                                                            .parse::<i64>()
                                                            .map(|n| json!(n))
                                                            .unwrap_or_else(|_| json!(last_id));
                                                        let req_body = json!({
                                                            "first": false,
                                                            "reqId": gen_req_id(),
                                                            "lastId": next_last,
                                                            "preIds": []
                                                        })
                                                        .to_string();
                                                        let f = ws_build_frame(1, cmd, sub_cmd, Some(&req_body));
                                                        let _ = ws_stream.send(Message::Binary(f.into())).await;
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
    let last_action_id = payload_root
        .get("lastActionId")
        .map(val_to_str)
        .filter(|s| !s.is_empty());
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
) -> PushMeta {
    let inner = decode_inner_envelope(session, outer);
    let root = inner.get("data").unwrap_or(&inner);

    for list_key in ["reacts", "reactGroups"] {
        if let Some(arr) = root.get(list_key).and_then(|v| v.as_array()) {
            let is_group = list_key == "reactGroups";
            for r in arr {
                let to_uid = r.get("toUid").or_else(|| r.get("idTo")).map(val_to_str).unwrap_or_default();
                let from_uid = r.get("fromUid").map(val_to_str).unwrap_or_default();
                let conv_id = if is_group {
                    if to_uid.starts_with('g') { to_uid } else { format!("g{to_uid}") }
                } else if from_uid == session.uid || from_uid == "0" {
                    to_uid
                } else {
                    from_uid
                };
                if conv_id.is_empty() {
                    continue;
                }
                if let Some(params_val) = r.get("content").and_then(|c| c.get("params")).or_else(|| r.get("content")) {
                    let parsed = match params_val {
                        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                        other => other.clone(),
                    };
                    let r_icon = parsed.get("rIcon").and_then(|v| v.as_str()).unwrap_or("");
                    let r_type = parsed.get("rType").and_then(val_to_i64).unwrap_or(3) as i32;
                    let emoji = reaction_icon_to_emoji(r_icon, r_type);
                    if let Some(rmsg) = parsed.get("rMsg").and_then(|v| v.as_array()) {
                        for target in rmsg {
                            let mid = target.get("gMsgID").map(val_to_str).filter(|s| !s.is_empty())
                                .unwrap_or_else(|| target.get("cMsgID").map(val_to_str).unwrap_or_default());
                            if !mid.is_empty() {
                                if let Ok(st) = storage.lock() {
                                    if let Some(updated) = st.append_message_reaction(&conv_id, &mid, emoji) {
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
            let msg_type = content_val
                .get("msgType")
                .or_else(|| c.get("msgType"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let is_undo = act.contains("undo") || msg_type == "chat.undo";
            if !is_undo {
                continue;
            }
            let data_obj = content_val.get("data").unwrap_or(&content_val);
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
                if to_uid.starts_with('g') { to_uid } else { format!("g{to_uid}") }
            } else if from_uid == session.uid || from_uid == "0" || from_uid.is_empty() {
                to_uid
            } else {
                from_uid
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
                    if let Some(updated) = st.mark_message_undone(&conv_id, &mid) {
                        let _ = event_tx.send(AppEvent::MessageUpdated(updated));
                        (repaint)();
                    }
                }
            }
        }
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
    for mut msg in extracted {
        let is_group = msg.conv_id.starts_with('g');
        let peer_id = msg.conv_id.trim_start_matches('g').to_string();

        if let Ok(st) = storage.lock() {
            if !msg.is_self && msg.sender_name.is_empty() && !msg.sender_id.is_empty() {
                if let Some(sender_conv) = st.get_conversation(&msg.sender_id) {
                    if !sender_conv.name.is_empty() && sender_conv.name != sender_conv.peer_id {
                        msg.sender_name = sender_conv.name;
                    }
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

        if let Ok(st) = storage.lock() {
            let _ = st.insert_message(&msg);
            let _ = st.update_conversation_preview(
                &msg.conv_id,
                &peer_id,
                &display_sender,
                is_group,
                &msg.content,
                msg.timestamp_ms,
                if msg.is_self { 0 } else { 1 },
            );
            if let Some(conv) = st.get_conversation(&msg.conv_id) {
                if !conv.name.is_empty() && conv.name != conv.peer_id {
                    notify_title = if is_group && !msg.sender_name.is_empty() {
                        format!("{} — {}", conv.name, msg.sender_name)
                    } else {
                        conv.name.clone()
                    };
                }
                if is_group && (conv.name == conv.peer_id || conv.avatar_url.is_empty()) {
                    unknown_gids.push(conv.peer_id);
                } else if !is_group && (conv.name == conv.peer_id || conv.avatar_url.is_empty()) {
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
                body: msg.content.clone(),
            });
        }

        let _ = event_tx.send(AppEvent::IncomingMessage(msg));
        (repaint)();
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
    let uid_from = item.get("uidFrom").map(val_to_str).unwrap_or_default();
    let id_to = item.get("idTo").map(val_to_str).unwrap_or_default();
    let is_self = uid_from == "0" || uid_from == self_uid;

    let conv_id = if is_group {
        if id_to.starts_with('g') {
            id_to.clone()
        } else {
            format!("g{id_to}")
        }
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
            self_uid.to_string()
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

    let thumb_url = first_valid_url(
        &obj,
        &["thumb", "thumbUrl", "hdThumb", "normalUrl", "oriUrl", "href"],
    );
    let mut file_url = first_valid_url(
        &obj,
        &["hdUrl", "oriUrl", "href", "normalUrl", "thumb", "thumbUrl"],
    );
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
                let desc = obj
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                match (title, desc) {
                    (Some(t), Some(d)) if t != d => format!("[Liên kết] {t}\n{d}"),
                    (Some(t), _) => format!("[Liên kết] {t}"),
                    _ => "[Thẻ chia sẻ]".to_string(),
                }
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
                    {"idTo": "1000000000000000003", "isGroup": 0},
                    {"idTo": "2000000000000000001", "isGroup": 1},
                    {"idTo": "1000000000000000003", "isGroup": 0}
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
    }
}
