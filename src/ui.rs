//! Native GPU-accelerated 3-pane Zalo PC UI (`eframe` / `egui`).

use crate::ai_bridge::{parse_provider_config_paste, DEFAULT_AI_MODEL};
use crate::config::ZALO_BUILD_PROVENANCE;
use crate::map_view::{
    extract_map_coords, google_maps_url, lat_lon_to_tile_xy, osm_tile_url, osm_web_url,
    parse_lat_lon_pair, tile_xy_to_lat_lon, visible_tile_offset_bounds, wrapped_tile_delta_x,
    MapCoords,
};
use crate::models::{
    AiAddonAssetInfo, AiAddonSettings, AiChatMode, AiFileAction, AiMessageRecord, AiModelItem,
    AppEvent, AuthPhase, ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope,
    GroupMemberItem, NotificationCategory, NotificationSettings, PhoneLookupUser,
    PinStatusSnapshot, PlaceHit, SearchHit, StickerItem, UiCommand, WsStatus, AI_CONV_ID,
};
use crate::pin_lock::{
    format_timeout_label, preset_index_for_secs, validate_5_digit_pin, AUTO_LOCK_PRESET_SECS,
    DEFAULT_AUTO_LOCK_SECS,
};
use crate::protocol::{
    format_file_size, format_link_sidebar_preview, parse_sprite_meta, resize_media_rgba,
    spawn_worker, WorkerHandle,
};
use crate::ram_monitor::{sample_current_process_ram, RamStats};
use crate::storage::{canonical_conv_id, compare_zalo_msg_id, sanitize_profile_name, Storage};
use crate::theme::{
    paint_linear_gradient, paint_prism_hairline, paint_rounded_gradient, paint_soft_shadow,
    paint_theme_preview, rounded_gradient_shapes, soft_shadow_shape, GradientAxis, ThemePreset,
    ThemeSpec,
};
use crate::updater::{
    detect_current_install_mode, ChangelogLine, InstallMode, PendingUpdateLaunch,
    UpdateReleaseInfo, CURRENT_VERSION, GITHUB_RELEASES_PAGE_URL,
};
use crate::url_guard::{is_safe_http_url, is_windows_reserved_name, open_safe_http_url};
use crate::win_emoji::{
    contains_cjk, contains_hangul, emoji_categories, emoji_only_count, extract_first_http_url,
    tokenize_rich_text, ColorEmojiRenderer, RichToken,
};
use crate::win_native::{
    copy_image_rgba_to_clipboard, open_local_file_with_shell, pick_ai_addon_exe_file,
    pick_ai_document_or_image_file, pick_any_file, pick_photo_file, pick_save_download_path,
    reveal_file_in_explorer, sanitize_windows_filename, save_file_copy_dialog,
    save_image_png_dialog, TrayAction, WinNotifier,
};
use chrono::{Datelike, Local, TimeZone};
use egui::{
    Align, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Layout, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Vec2,
};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_AVATAR_CACHE: usize = 150;
const MAX_MEDIA_CACHE: usize = 240;
const MAX_OSM_CACHE: usize = 64;
const MAX_EMOJI_CACHE: usize = 512;
const MAX_MESSAGES_CONVS_CACHE: usize = 12;
const MAX_MESSAGES_PER_CONV: usize = 1_500;
const MAX_CONV_MEDIA_CACHE: usize = 8;
const MAX_GROUP_MEMBERS_CACHE: usize = 8;
const MAX_FAILED_IMAGES_CACHE: usize = 2_000;
const MAX_SEEN_SENT_CACHE: usize = 500;
const MAX_LOGS_CACHE: usize = 1_000;
const MAX_EXPANDED_LINKS_CACHE: usize = 500;
const MAX_HISTORY_NOTES_CACHE: usize = 64;
const SEARCH_DEBOUNCE_MS: u64 = 280;
const RECENT_EMOJIS_FILE: &str = "recent_emojis.txt";
const DEFAULT_RECENT_EMOJIS: &[&str] = &["😂", "❤️", "👍", "😭", "😍", "🙏", "🎉", "🔥"];
const ALL_ZALO_REACTIONS: &[(&str, i32, &str, &str)] = &[
    ("/-heart", 5, "❤️", "Thả tim"),
    ("/-strong", 3, "👍", "Thích"),
    (":>", 0, "😆", "Haha"),
    (":o", 2, "😮", "Wow"),
    (":-((", 1, "😢", "Buồn"),
    (":-h", 4, "😠", "Phẫn nộ"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvFilter {
    All,
    Friends,
    Groups,
    Unread,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConvInfoTab {
    PhotoVideo,
    File,
    Link,
    Location,
    Members,
}

struct MapModalState {
    center_lat: f64,
    center_lon: f64,
    zoom: u8,
    marker_lat: f64,
    marker_lon: f64,
    label: String,
    pick_mode: bool,
    target_conv_id: Option<String>,
    target_peer_id: Option<String>,
    target_is_group: bool,
    search_query: String,
    coord_input: String,
    place_results: Vec<PlaceHit>,
    searching: bool,
    error: Option<String>,
    wheel_accum: f32,
    last_wheel_zoom: Option<Instant>,
}

struct ForwardModalState {
    msg: ChatMessage,
    filter: String,
    selected_conv_ids: HashSet<String>,
}

struct GroupCallModalState {
    conv_id: String,
    peer_id: String,
    conv_name: String,
    is_video: bool,
    selected_uids: HashSet<String>,
    preselected: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MobileSyncBannerKind {
    Active,
    Success,
    Warning,
    Error,
}

fn classify_mobile_sync_banner(active: bool, message: &str) -> MobileSyncBannerKind {
    if active {
        return MobileSyncBannerKind::Active;
    }
    let lower = message.trim().to_lowercase();
    if lower.contains("đã hủy") || lower.contains("từ chối yêu cầu") || lower.contains("đang bận") {
        return MobileSyncBannerKind::Warning;
    }
    if lower.contains("lỗi")
        || lower.contains("thất bại")
        || lower.contains("không hợp lệ")
        || lower.contains("không thể")
        || lower.contains("không trả về")
        || lower.contains("không có tin nhắn")
        || lower.contains("không tạo được")
        || lower.contains("từ chối tải")
        || lower.contains("quá nhiều chuyển hướng")
        || lower.contains("từ chối chuyển hướng")
        || lower.contains("rỗng khi chuyển hướng")
    {
        return MobileSyncBannerKind::Error;
    }
    MobileSyncBannerKind::Success
}

#[derive(Debug, Clone, Copy)]
enum RailIcon {
    Search,
    Chat,
    Friends,
    Groups,
    AddAccount,
    Sync,
    Update { has_update: bool },
    Bell(bool),
    Theme,
    Log,
    Logout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateUiState {
    Idle,
    Checking,
    UpToDate {
        checked_at: String,
    },
    Available,
    Downloading {
        downloaded: u64,
        total: u64,
    },
    ReadyToInstall {
        installer_path: PathBuf,
        version: String,
        sha256_verified: bool,
    },
    Error(String),
}

enum PickerResult {
    Photo {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        filename: String,
        bytes: Vec<u8>,
        width: u32,
        height: u32,
    },
    File {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        path: std::path::PathBuf,
    },
    LightboxSaved {
        result: Result<Option<std::path::PathBuf>, String>,
    },
    AiAttachmentPicked {
        path: std::path::PathBuf,
    },
    AiAddonExePicked {
        path: std::path::PathBuf,
    },
    AiFileSaved {
        result: Result<Option<std::path::PathBuf>, String>,
    },
    Error(String),
}

#[derive(Debug, Clone)]
struct AiSidebarCardState {
    visible: bool,
    addon_installed: bool,
    enabled: bool,
    busy: bool,
    model_label: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct AiHeaderState {
    is_ai_conv: bool,
    show_header_ai_btn: bool,
    addon_installed: bool,
    enabled: bool,
}

#[derive(Debug, Clone)]
struct AiSendToZaloModal {
    path: PathBuf,
    filename: String,
    is_image: bool,
    filter: String,
}

struct StagedPhoto {
    filename: String,
    rgba_bytes: Vec<u8>,
    width: u32,
    height: u32,
    preview_tex: TextureHandle,
}

#[derive(Default, Clone, Copy)]
struct FontStackState {
    cjk_loaded: bool,
    hangul_loaded: bool,
}

#[derive(Clone, Copy)]
struct RichTextStyle {
    font_size: f32,
    emoji_px: f32,
    text_color: Color32,
    link_color: Color32,
}

struct LightboxTex {
    tex: TextureHandle,
    size: Vec2,
    full_dims: Option<(usize, usize)>,
}

#[derive(Clone)]
struct LightboxItem {
    conv_id: String,
    msg_id: String,
    thumb_url: String,
    file_url: String,
    title: String,
    failed_urls: HashSet<String>,
}

impl LightboxItem {
    fn has_any_http_url(&self) -> bool {
        is_safe_http_url(self.file_url.trim()) || is_safe_http_url(self.thumb_url.trim())
    }

    fn best_url(
        &self,
        failed: &HashSet<String>,
        media_textures: &HashMap<String, (TextureHandle, Vec2)>,
    ) -> &str {
        let file = self.file_url.trim();
        let thumb = self.thumb_url.trim();
        let is_failed = |u: &str| failed.contains(u) || self.failed_urls.contains(u);
        if is_safe_http_url(file) && !is_failed(file) {
            return file;
        }
        if is_safe_http_url(thumb) && !is_failed(thumb) {
            return thumb;
        }
        if is_local_media_url(thumb) && media_textures.contains_key(thumb) {
            return thumb;
        }
        if is_local_media_url(file) && media_textures.contains_key(file) {
            return file;
        }
        if is_safe_http_url(file) && !self.failed_urls.contains(file) {
            return file;
        }
        if is_safe_http_url(thumb) && !self.failed_urls.contains(thumb) {
            return thumb;
        }
        ""
    }

    fn fallback_url_after_failure(
        &self,
        failed_url: &str,
        tried: &HashSet<String>,
    ) -> Option<String> {
        let file = self.file_url.trim();
        let thumb = self.thumb_url.trim();
        let failed = failed_url.trim();
        let candidate = if failed == file {
            thumb
        } else if failed == thumb {
            file
        } else if is_safe_http_url(thumb)
            && !tried.contains(thumb)
            && !self.failed_urls.contains(thumb)
        {
            thumb
        } else {
            file
        };
        if !candidate.is_empty()
            && candidate != failed
            && is_safe_http_url(candidate)
            && !tried.contains(candidate)
            && !self.failed_urls.contains(candidate)
        {
            Some(candidate.to_string())
        } else {
            None
        }
    }
}

struct LightboxFullTex {
    url: String,
    tex: TextureHandle,
    size: Vec2,
    width: usize,
    height: usize,
    rgba: Arc<Vec<u8>>,
}

struct ImageLightboxState {
    items: Vec<LightboxItem>,
    index: usize,
    active_url: String,
    tried_urls: HashSet<String>,
    loading: bool,
    error: Option<String>,
    full_tex: Option<LightboxFullTex>,
    zoom: f32,
    pan: Vec2,
    status_note: Option<String>,
    wheel_accum: f32,
    last_wheel_zoom: Option<Instant>,
    took_focus: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    last_top_bar_rect: Rect,
    #[cfg_attr(not(test), allow(dead_code))]
    last_view_rect: Rect,
    #[cfg_attr(not(test), allow(dead_code))]
    last_img_rect: Option<Rect>,
    #[cfg_attr(not(test), allow(dead_code))]
    last_card_rect: Option<Rect>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkCardView {
    caption: String,
    domain: String,
    title: String,
    desc: String,
    url: String,
}

fn clamp_ui_text(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

fn collapse_clean_lines(raw: &str, url: &str) -> Vec<String> {
    let url_trim = url.trim();
    let mut lines: Vec<String> = Vec::new();
    let mut blank_run = 0usize;
    for line in raw.replace("\r\n", "\n").lines() {
        let t = line.trim();
        if t.is_empty() {
            if !lines.is_empty() && blank_run == 0 {
                lines.push(String::new());
            }
            blank_run += 1;
            continue;
        }
        if !url_trim.is_empty() && t == url_trim {
            continue;
        }
        lines.push(t.to_string());
        blank_run = 0;
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

fn take_nonempty_rest(lines: &[String], start_idx: usize) -> (String, String) {
    let slice = lines.get(start_idx..).unwrap_or(&[]);
    let Some(first_rel) = slice.iter().position(|l| !l.is_empty()) else {
        return (String::new(), String::new());
    };
    let first = slice[first_rel].clone();
    let tail = &slice[first_rel + 1..];
    let tail_trimmed = match tail.iter().position(|l| !l.is_empty()) {
        Some(pos) => tail[pos..].join("\n"),
        None => String::new(),
    };
    (first, tail_trimmed)
}

fn parse_link_card_view(m: &ChatMessage) -> Option<LinkCardView> {
    let content_trim = m.content.trim();
    let is_legacy_link = content_trim.starts_with("[Liên kết]");
    let is_rec_link = m.msg_type == "chat.recommended"
        && !content_trim.starts_with("[Cuộc gọi")
        && !content_trim.starts_with("[Danh thiếp");
    if !is_rec_link && !is_legacy_link {
        return None;
    }

    let url = if is_safe_http_url(&m.file_url) {
        m.file_url.trim().to_string()
    } else {
        extract_first_http_url(content_trim)
            .filter(|u| is_safe_http_url(u))
            .unwrap_or_default()
    };
    if url.is_empty() {
        return None;
    }

    let domain = url::Url::parse(&url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();

    let (caption, title, desc) = if let Some((cap_part, meta_part)) = content_trim.split_once("\n──\n")
    {
        let cap_lines = collapse_clean_lines(cap_part, &url);
        let meta_lines = collapse_clean_lines(meta_part, &url);
        let cap = cap_lines.join("\n");
        let (first_meta, rest_meta) = take_nonempty_rest(&meta_lines, 0);
        (cap, first_meta, rest_meta)
    } else if is_legacy_link {
        let body = content_trim
            .strip_prefix("[Liên kết]")
            .unwrap_or(content_trim)
            .trim();
        let lines = collapse_clean_lines(body, &url);
        if lines.is_empty() {
            (String::new(), String::new(), String::new())
        } else if lines.len() >= 2
            && (lines[0].starts_with('@')
                || lines[0].contains("http://")
                || lines[0].contains("https://"))
        {
            let (title, desc) = take_nonempty_rest(&lines, 1);
            (lines[0].clone(), title, desc)
        } else {
            let (title, desc) = take_nonempty_rest(&lines, 0);
            (String::new(), title, desc)
        }
    } else {
        let lines = collapse_clean_lines(content_trim, &url);
        let (title, desc) = take_nonempty_rest(&lines, 0);
        (String::new(), title, desc)
    };

    let final_title = if !title.is_empty() {
        title
    } else if !domain.is_empty() {
        domain.clone()
    } else {
        url.clone()
    };

    Some(LinkCardView {
        caption,
        domain,
        title: clamp_ui_text(&final_title, 180),
        desc,
        url,
    })
}

fn load_recent_emojis() -> Vec<String> {
    let path = Storage::data_dir().join(RECENT_EMOJIS_FILE);
    if let Ok(raw) = std::fs::read_to_string(path) {
        let mut out: Vec<String> = raw
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if !out.is_empty() {
            out.truncate(24);
            return out;
        }
    }
    DEFAULT_RECENT_EMOJIS.iter().map(|s| (*s).to_string()).collect()
}

fn save_recent_emojis(items: Vec<String>) {
    std::thread::spawn(move || {
        let dir = Storage::data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(RECENT_EMOJIS_FILE), items.join("\n"));
    });
}

fn is_osm_tile_url(url: &str) -> bool {
    let clean = url.trim();
    if let Ok(parsed) = url::Url::parse(clean) {
        if let Some(host) = parsed.host_str() {
            let h = host.trim_end_matches('.').to_ascii_lowercase();
            return h == "tile.openstreetmap.org" || h.ends_with(".tile.openstreetmap.org");
        }
    }
    false
}

fn is_photo_msg_type(msg_type: &str) -> bool {
    let mt = msg_type.trim().to_ascii_lowercase();
    matches!(mt.as_str(), "chat.photo" | "photo" | "chat.doodle" | "chat.gif")
        || mt.starts_with("chat.photo.")
}

fn is_video_msg_type(msg_type: &str) -> bool {
    let mt = msg_type.trim().to_ascii_lowercase();
    matches!(
        mt.as_str(),
        "chat.video" | "video" | "chat.video.msg" | "chat.video.live.msg"
    ) || mt.starts_with("chat.video.")
}

fn message_media_kinds(m: &ChatMessage) -> Vec<ConvMediaKind> {
    let mut kinds = Vec::new();
    let mt_low = m.msg_type.trim().to_ascii_lowercase();
    if is_visual_media_msg(m) || mt_low.contains("video") || mt_low.contains("photo") {
        kinds.push(ConvMediaKind::PhotoVideo);
    }
    if m.msg_type == "share.file"
        || m.msg_type.contains("file")
        || m.msg_type == "chat.voice"
    {
        kinds.push(ConvMediaKind::File);
    }
    if parse_link_card_view(m).is_some()
        || m.msg_type == "chat.recommended"
        || extract_first_http_url(&m.content).is_some()
    {
        kinds.push(ConvMediaKind::Link);
    }
    if m.msg_type == "chat.location.new"
        || extract_map_coords(&m.msg_type, &m.content, &m.file_url).is_some()
    {
        kinds.push(ConvMediaKind::Location);
    }
    kinds
}

fn validate_new_profile_input(raw: &str, active_profile: Option<&str>) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Vui lòng nhập tên profile (chỉ dùng chữ cái không dấu, số, '_' hoặc '-').".to_string(),
        );
    }
    if trimmed.starts_with('-') {
        return Err("Tên profile không được bắt đầu bằng dấu '-'.".to_string());
    }
    if trimmed.len() > 32 {
        return Err("Tên profile tối đa 32 ký tự.".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(
            "Tên profile chỉ được chứa chữ cái không dấu (a-z, A-Z), chữ số (0-9), '_' hoặc '-'."
                .to_string(),
        );
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "default" {
        return Err(
            "Tên 'default' dành riêng cho tài khoản chính — hãy bấm Mở ở dòng default bên dưới."
                .to_string(),
        );
    }
    if is_windows_reserved_name(&lower) {
        return Err(format!(
            "'{trimmed}' là tên thiết bị hệ thống Windows không được phép dùng."
        ));
    }
    let Some(clean) = sanitize_profile_name(&lower) else {
        return Err("Tên profile không hợp lệ.".to_string());
    };
    let clean_lower = clean.to_ascii_lowercase();
    if active_profile.is_some_and(|cur| cur.eq_ignore_ascii_case(&clean_lower)) {
        return Err(format!(
            "Profile '{clean_lower}' đang được mở ở cửa sổ hiện tại."
        ));
    }
    Ok(clean_lower)
}

fn compute_next_profile_name(
    saved: &[String],
    active_profile: Option<&str>,
    recent_launched: &HashMap<String, Instant>,
) -> String {
    let mut used: HashSet<String> = saved.iter().map(|s| s.to_ascii_lowercase()).collect();
    if let Some(cur) = active_profile {
        used.insert(cur.to_ascii_lowercase());
    }
    for (k, ts) in recent_launched {
        if ts.elapsed() < Duration::from_secs(60) {
            used.insert(k.to_ascii_lowercase());
        }
    }
    for n in 2..1000 {
        let candidate = format!("acc{n}");
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    "acc999".to_string()
}

fn consume_wheel_zoom_steps(
    accum: &mut f32,
    raw_delta_y: f32,
    threshold: f32,
    can_step: bool,
) -> i32 {
    if raw_delta_y.abs() <= 0.01 {
        return 0;
    }
    if (*accum > 0.0 && raw_delta_y < 0.0) || (*accum < 0.0 && raw_delta_y > 0.0) {
        *accum = 0.0;
    }
    *accum += raw_delta_y;
    if can_step && accum.abs() >= threshold {
        let step = if *accum > 0.0 { 1 } else { -1 };
        *accum = 0.0;
        step
    } else {
        0
    }
}

fn clamp_lightbox_pan(pan: Vec2, disp: Vec2, view_size: Vec2) -> Vec2 {
    let max_x = ((disp.x - view_size.x) * 0.5).max(0.0) + 48.0;
    let max_y = ((disp.y - view_size.y) * 0.5).max(0.0) + 48.0;
    Vec2::new(pan.x.clamp(-max_x, max_x), pan.y.clamp(-max_y, max_y))
}

fn paint_osm_attribution_pill(
    painter: &egui::Painter,
    map_rect: Rect,
    font_size: f32,
    t: &ThemeSpec,
) {
    let galley = painter.layout_no_wrap(
        "© OpenStreetMap".to_string(),
        FontId::proportional(font_size),
        t.text_primary,
    );
    let pad = Vec2::new(6.0, 2.0);
    let pill_sz = galley.size() + pad * 2.0;
    let pill_max = map_rect.max - Vec2::new(4.0, 4.0);
    let pill_rect = Rect::from_min_max(pill_max - pill_sz, pill_max);
    let pill_bg = Color32::from_rgba_unmultiplied(t.card_bg.r(), t.card_bg.g(), t.card_bg.b(), 220);
    painter.rect(
        pill_rect,
        CornerRadius::same(4),
        pill_bg,
        Stroke::new(0.8_f32, t.border),
        StrokeKind::Inside,
    );
    painter.galley(pill_rect.min + pad, galley, t.text_primary);
}

struct AtomicFlagGuard(Arc<AtomicBool>);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Clone, Debug)]
enum FileDownloadUiState {
    Downloading {
        req_id: u64,
        filename: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Completed {
        path: PathBuf,
        filename: String,
        bytes: u64,
    },
    Failed {
        error: String,
    },
}

pub struct ZaloNativeApp {
    worker: WorkerHandle,
    event_rx: mpsc::UnboundedReceiver<AppEvent>,
    picker_tx: std::sync::mpsc::Sender<PickerResult>,
    picker_rx: std::sync::mpsc::Receiver<PickerResult>,
    open_dialog_in_flight: Arc<AtomicBool>,
    save_dialog_in_flight: Arc<AtomicBool>,

    notifier: Option<WinNotifier>,
    notification_settings: NotificationSettings,
    show_notification_modal: bool,
    notify_conv_filter: String,
    was_window_focused: bool,
    last_window_title: String,

    active_profile: Option<String>,
    show_accounts_modal: bool,
    cached_profiles: Vec<String>,
    recently_launched_profiles: HashMap<String, Instant>,
    last_quick_launch: Option<Instant>,
    new_profile_input: String,
    account_launch_error: Option<String>,

    auth_phase: AuthPhase,
    qr_texture: Option<TextureHandle>,
    logged_uid: String,
    logged_name: String,
    self_avatar_url: String,

    ws_status: WsStatus,
    sync_status: String,
    mobile_sync_active: bool,
    mobile_sync_banner: String,
    conversations: Vec<Conversation>,
    selected_conv_id: Option<String>,
    messages_by_conv: HashMap<String, Arc<Vec<ChatMessage>>>,
    messages_lru: VecDeque<String>,
    history_loading_convs: HashSet<String>,
    history_notes: HashMap<String, String>,
    history_notes_order: VecDeque<String>,

    avatar_textures: HashMap<String, TextureHandle>,
    avatar_order: VecDeque<String>,
    media_textures: HashMap<String, (TextureHandle, Vec2)>,
    media_order: VecDeque<String>,
    osm_textures: HashMap<String, (TextureHandle, Vec2)>,
    osm_order: VecDeque<String>,
    requested_images: HashSet<String>,
    failed_images: HashSet<String>,
    failed_image_reasons: HashMap<String, String>,
    failed_images_order: VecDeque<String>,
    lvz_logo_frames: Vec<TextureHandle>,
    anim_start: Instant,

    font_state: FontStackState,
    fonts_dirty: bool,
    emoji_renderer: Option<ColorEmojiRenderer>,
    emoji_textures: HashMap<String, TextureHandle>,
    emoji_order: VecDeque<String>,
    recent_emojis: Vec<String>,
    show_emoji_picker: bool,
    active_emoji_tab: usize,
    emoji_search: String,
    open_reaction_menu_id: Option<String>,
    open_more_menu_id: Option<String>,
    expanded_links: HashSet<String>,
    expanded_links_order: VecDeque<String>,
    show_chat_search: bool,
    chat_search_query: String,
    chat_search_kind: Option<ConvMediaKind>,
    chat_search_hits: Vec<ChatMessage>,
    chat_search_index: usize,
    chat_search_loading: bool,
    chat_search_req_id: u64,
    chat_search_debounce_at: Option<Instant>,
    chat_search_focus_once: bool,
    viewing_history_window_conv: Option<String>,
    jump_target_msg_id: Option<String>,
    jump_pending_load: bool,
    load_around_req_id: u64,
    highlighted_msg: Option<(String, Instant)>,

    show_global_search: bool,
    global_search_query: String,
    global_search_scope: GlobalSearchScope,
    global_search_convs: Vec<Conversation>,
    global_search_hits: Vec<SearchHit>,
    global_search_loading: bool,
    global_search_req_id: u64,
    global_search_debounce_at: Option<Instant>,
    global_search_focus_once: bool,
    phone_lookup_input: String,
    phone_lookup_loading: bool,
    phone_lookup_result: Option<PhoneLookupUser>,
    phone_lookup_error: Option<String>,

    show_info_panel: bool,
    info_tab: ConvInfoTab,
    conv_media_cache: HashMap<(String, ConvMediaKind), Arc<Vec<ChatMessage>>>,
    conv_media_lru: VecDeque<(String, ConvMediaKind)>,
    conv_media_loading: HashSet<(String, ConvMediaKind)>,
    conv_media_notes: HashMap<(String, ConvMediaKind), String>,
    group_members_cache: HashMap<String, (usize, Arc<Vec<GroupMemberItem>>)>,
    group_members_lru: VecDeque<String>,
    group_members_loading: HashSet<String>,
    group_members_error: HashMap<String, String>,
    group_member_filter: String,

    map_modal: Option<MapModalState>,
    map_search_req_id: u64,
    forward_modal: Option<ForwardModalState>,
    group_call_modal: Option<GroupCallModalState>,
    call_available: bool,
    in_call: bool,
    call_status_text: String,
    toast: Option<(String, bool, Instant)>,

    lightbox: Option<ImageLightboxState>,
    scroll_to_bottom_once: bool,

    show_sticker_picker: bool,
    active_sticker_cate: i64,
    sticker_packs: HashMap<i64, Vec<StickerItem>>,
    sticker_packs_loading: HashSet<i64>,
    sticker_packs_error: HashMap<i64, String>,

    search_query: String,
    conv_filter: ConvFilter,
    draft_text: String,
    drafts_by_conv: HashMap<String, String>,
    ime_composing: bool,
    reply_target: Option<ChatMessage>,
    staged_photo: Option<StagedPhoto>,
    send_error: Option<String>,
    upload_status: Option<(String, String)>,
    last_typing_sent: Instant,
    seen_sent: HashSet<String>,
    seen_sent_order: VecDeque<String>,

    theme: ThemePreset,
    show_theme_modal: bool,
    show_logs: bool,
    logs: Vec<String>,

    pending_update: Arc<Mutex<Option<PendingUpdateLaunch>>>,
    show_update_modal: bool,
    update_banner_dismissed: bool,
    update_state: UpdateUiState,
    update_release: Option<UpdateReleaseInfo>,
    update_install_mode: InstallMode,

    ai_addon_available: bool,
    ai_addon_path: Option<PathBuf>,
    ai_adjacent_path: Option<PathBuf>,
    ai_settings: AiAddonSettings,
    ai_draft_settings: AiAddonSettings,
    ai_addon_asset: Option<AiAddonAssetInfo>,
    ai_addon_checking: bool,
    ai_addon_downloading: Option<(u64, u64)>,
    ai_addon_dl_error: Option<String>,
    ai_messages: Vec<AiMessageRecord>,
    ai_models: Vec<AiModelItem>,
    ai_models_loading: bool,
    ai_models_error: Option<String>,
    ai_mode: AiChatMode,
    ai_draft: String,
    ai_attachment_path: Option<PathBuf>,
    ai_attachment_name: String,
    ai_target_lang: String,
    ai_export_format: String,
    ai_export_filename: String,
    ai_status_line: String,
    ai_active_req_id: Option<u64>,
    ai_next_req_id: u64,
    show_ai_modal: bool,
    ai_show_api_key: bool,
    ai_prompt_auto_shown: bool,
    ai_header_key_draft: String,
    ai_header_val_draft: String,
    ai_config_paste_draft: String,
    ai_config_paste_error: Option<String>,
    ai_send_modal: Option<AiSendToZaloModal>,
    file_download_status: Option<FileDownloadUiState>,
    file_download_next_req_id: u64,

    pin_state: PinStatusSnapshot,
    pin_unlock_input: String,
    pin_unlock_error: Option<String>,
    pin_forgot_confirm: bool,
    show_pin_modal: bool,
    pin_setup_current: String,
    pin_setup_new: String,
    pin_setup_confirm: String,
    pin_setup_show_digits: bool,
    pin_setup_error: Option<String>,
    pin_slider_idx: usize,
    last_user_activity: Instant,
    pin_auto_lock_sent: bool,
    pin_cooldown_synced_at: Instant,

    ram: RamStats,
    last_ram_sample: Instant,
}

impl ZaloNativeApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        pending_update: Arc<Mutex<Option<PendingUpdateLaunch>>>,
    ) -> Self {
        let font_state = FontStackState::default();
        install_system_fonts(&cc.egui_ctx, false, false);
        let lvz_logo_frames = load_lvz_logo_frames(&cc.egui_ctx);
        let emoji_renderer = ColorEmojiRenderer::new(48);
        let recent_emojis = load_recent_emojis();

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (picker_tx, picker_rx) = std::sync::mpsc::channel();
        let egui_ctx = cc.egui_ctx.clone();
        let repaint = Arc::new(move || {
            egui_ctx.request_repaint();
        });
        let worker = spawn_worker(event_tx, repaint);

        let notification_settings = NotificationSettings::load_saved();
        let notifier = WinNotifier::new();
        notifier.set_notifications_enabled(notification_settings.enabled);
        let active_profile = Storage::active_profile();
        let cached_profiles = Storage::list_profiles();
        let recent_empty = HashMap::new();
        let next_profile =
            compute_next_profile_name(&cached_profiles, active_profile.as_deref(), &recent_empty);
        let app = Self {
            worker,
            event_rx,
            picker_tx,
            picker_rx,
            open_dialog_in_flight: Arc::new(AtomicBool::new(false)),
            save_dialog_in_flight: Arc::new(AtomicBool::new(false)),
            notifier: Some(notifier),
            notification_settings,
            show_notification_modal: false,
            notify_conv_filter: String::new(),
            was_window_focused: true,
            last_window_title: String::new(),
            active_profile,
            show_accounts_modal: false,
            cached_profiles,
            recently_launched_profiles: recent_empty,
            last_quick_launch: None,
            new_profile_input: next_profile,
            account_launch_error: None,
            auth_phase: AuthPhase::Initializing,
            qr_texture: None,
            logged_uid: String::new(),
            logged_name: String::new(),
            self_avatar_url: String::new(),
            ws_status: WsStatus::Disconnected,
            sync_status: String::new(),
            mobile_sync_active: false,
            mobile_sync_banner: String::new(),
            conversations: Vec::new(),
            selected_conv_id: None,
            messages_by_conv: HashMap::new(),
            messages_lru: VecDeque::new(),
            history_loading_convs: HashSet::new(),
            history_notes: HashMap::new(),
            history_notes_order: VecDeque::new(),
            avatar_textures: HashMap::new(),
            avatar_order: VecDeque::new(),
            media_textures: HashMap::new(),
            media_order: VecDeque::new(),
            osm_textures: HashMap::new(),
            osm_order: VecDeque::new(),
            requested_images: HashSet::new(),
            failed_images: HashSet::new(),
            failed_image_reasons: HashMap::new(),
            failed_images_order: VecDeque::new(),
            lvz_logo_frames,
            anim_start: Instant::now(),
            font_state,
            fonts_dirty: false,
            emoji_renderer,
            emoji_textures: HashMap::new(),
            emoji_order: VecDeque::new(),
            recent_emojis,
            show_emoji_picker: false,
            active_emoji_tab: 0,
            emoji_search: String::new(),
            open_reaction_menu_id: None,
            open_more_menu_id: None,
            expanded_links: HashSet::new(),
            expanded_links_order: VecDeque::new(),
            show_chat_search: false,
            chat_search_query: String::new(),
            chat_search_kind: None,
            chat_search_hits: Vec::new(),
            chat_search_index: 0,
            chat_search_loading: false,
            chat_search_req_id: 0,
            chat_search_debounce_at: None,
            chat_search_focus_once: false,
            viewing_history_window_conv: None,
            jump_target_msg_id: None,
            jump_pending_load: false,
            load_around_req_id: 0,
            highlighted_msg: None,
            show_global_search: false,
            global_search_query: String::new(),
            global_search_scope: GlobalSearchScope::All,
            global_search_convs: Vec::new(),
            global_search_hits: Vec::new(),
            global_search_loading: false,
            global_search_req_id: 0,
            global_search_debounce_at: None,
            global_search_focus_once: false,
            phone_lookup_input: String::new(),
            phone_lookup_loading: false,
            phone_lookup_result: None,
            phone_lookup_error: None,
            show_info_panel: false,
            info_tab: ConvInfoTab::PhotoVideo,
            conv_media_cache: HashMap::new(),
            conv_media_lru: VecDeque::new(),
            conv_media_loading: HashSet::new(),
            conv_media_notes: HashMap::new(),
            group_members_cache: HashMap::new(),
            group_members_lru: VecDeque::new(),
            group_members_loading: HashSet::new(),
            group_members_error: HashMap::new(),
            group_member_filter: String::new(),
            map_modal: None,
            map_search_req_id: 0,
            forward_modal: None,
            group_call_modal: None,
            call_available: crate::call_bridge::locate_zalo_call_exe().is_some(),
            in_call: false,
            call_status_text: String::new(),
            toast: None,
            lightbox: None,
            scroll_to_bottom_once: false,
            show_sticker_picker: false,
            active_sticker_cate: 10130,
            sticker_packs: HashMap::new(),
            sticker_packs_loading: HashSet::new(),
            sticker_packs_error: HashMap::new(),
            search_query: String::new(),
            conv_filter: ConvFilter::All,
            draft_text: String::new(),
            drafts_by_conv: HashMap::new(),
            ime_composing: false,
            reply_target: None,
            staged_photo: None,
            send_error: None,
            upload_status: None,
            last_typing_sent: Instant::now() - Duration::from_secs(10),
            seen_sent: HashSet::new(),
            seen_sent_order: VecDeque::new(),
            theme: ThemePreset::load_saved(),
            show_theme_modal: false,
            show_logs: false,
            logs: Vec::new(),
            pending_update,
            show_update_modal: false,
            update_banner_dismissed: false,
            update_state: UpdateUiState::Idle,
            update_release: None,
            update_install_mode: detect_current_install_mode(),
            ai_addon_available: false,
            ai_addon_path: None,
            ai_adjacent_path: None,
            ai_settings: AiAddonSettings::default(),
            ai_draft_settings: AiAddonSettings::default(),
            ai_addon_asset: None,
            ai_addon_checking: false,
            ai_addon_downloading: None,
            ai_addon_dl_error: None,
            ai_messages: Vec::new(),
            ai_models: Vec::new(),
            ai_models_loading: false,
            ai_models_error: None,
            ai_mode: AiChatMode::Chat,
            ai_draft: String::new(),
            ai_attachment_path: None,
            ai_attachment_name: String::new(),
            ai_target_lang: "Tiếng Việt".to_string(),
            ai_export_format: "docx".to_string(),
            ai_export_filename: String::new(),
            ai_status_line: String::new(),
            ai_active_req_id: None,
            ai_next_req_id: 1,
            show_ai_modal: false,
            ai_show_api_key: false,
            ai_prompt_auto_shown: false,
            ai_header_key_draft: String::new(),
            ai_header_val_draft: String::new(),
            ai_config_paste_draft: String::new(),
            ai_config_paste_error: None,
            ai_send_modal: None,
            file_download_status: None,
            file_download_next_req_id: 1,
            pin_state: default_pin_status_snapshot(),
            pin_unlock_input: String::new(),
            pin_unlock_error: None,
            pin_forgot_confirm: false,
            show_pin_modal: false,
            pin_setup_current: String::new(),
            pin_setup_new: String::new(),
            pin_setup_confirm: String::new(),
            pin_setup_show_digits: false,
            pin_setup_error: None,
            pin_slider_idx: preset_index_for_secs(DEFAULT_AUTO_LOCK_SECS),
            last_user_activity: Instant::now(),
            pin_auto_lock_sent: false,
            pin_cooldown_synced_at: Instant::now(),
            ram: sample_current_process_ram(),
            last_ram_sample: Instant::now(),
        };
        app.apply_theme(&cc.egui_ctx);
        app
    }

    #[cfg(test)]
    fn new_for_test() -> (
        Self,
        mpsc::UnboundedSender<AppEvent>,
        mpsc::UnboundedReceiver<UiCommand>,
    ) {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (picker_tx, picker_rx) = std::sync::mpsc::channel();
        let pending_update = Arc::new(Mutex::new(None));
        let app = Self {
            worker: WorkerHandle::new_for_test(cmd_tx),
            event_rx,
            picker_tx,
            picker_rx,
            open_dialog_in_flight: Arc::new(AtomicBool::new(false)),
            save_dialog_in_flight: Arc::new(AtomicBool::new(false)),
            notifier: None,
            notification_settings: NotificationSettings {
                enabled: false,
                ..NotificationSettings::default()
            },
            show_notification_modal: false,
            notify_conv_filter: String::new(),
            was_window_focused: true,
            last_window_title: String::new(),
            active_profile: None,
            show_accounts_modal: false,
            cached_profiles: Vec::new(),
            recently_launched_profiles: HashMap::new(),
            last_quick_launch: None,
            new_profile_input: "acc2".to_string(),
            account_launch_error: None,
            auth_phase: AuthPhase::Authenticated,
            qr_texture: None,
            logged_uid: "100001".to_string(),
            logged_name: "Tester".to_string(),
            self_avatar_url: String::new(),
            ws_status: WsStatus::Connected,
            sync_status: String::new(),
            mobile_sync_active: false,
            mobile_sync_banner: String::new(),
            conversations: Vec::new(),
            selected_conv_id: None,
            messages_by_conv: HashMap::new(),
            messages_lru: VecDeque::new(),
            history_loading_convs: HashSet::new(),
            history_notes: HashMap::new(),
            history_notes_order: VecDeque::new(),
            avatar_textures: HashMap::new(),
            avatar_order: VecDeque::new(),
            media_textures: HashMap::new(),
            media_order: VecDeque::new(),
            osm_textures: HashMap::new(),
            osm_order: VecDeque::new(),
            requested_images: HashSet::new(),
            failed_images: HashSet::new(),
            failed_image_reasons: HashMap::new(),
            failed_images_order: VecDeque::new(),
            lvz_logo_frames: Vec::new(),
            anim_start: Instant::now(),
            font_state: FontStackState::default(),
            fonts_dirty: false,
            emoji_renderer: None,
            emoji_textures: HashMap::new(),
            emoji_order: VecDeque::new(),
            recent_emojis: Vec::new(),
            show_emoji_picker: false,
            active_emoji_tab: 0,
            emoji_search: String::new(),
            open_reaction_menu_id: None,
            open_more_menu_id: None,
            expanded_links: HashSet::new(),
            expanded_links_order: VecDeque::new(),
            show_chat_search: false,
            chat_search_query: String::new(),
            chat_search_kind: None,
            chat_search_hits: Vec::new(),
            chat_search_index: 0,
            chat_search_loading: false,
            chat_search_req_id: 0,
            chat_search_debounce_at: None,
            chat_search_focus_once: false,
            viewing_history_window_conv: None,
            jump_target_msg_id: None,
            jump_pending_load: false,
            load_around_req_id: 0,
            highlighted_msg: None,
            show_global_search: false,
            global_search_query: String::new(),
            global_search_scope: GlobalSearchScope::All,
            global_search_convs: Vec::new(),
            global_search_hits: Vec::new(),
            global_search_loading: false,
            global_search_req_id: 0,
            global_search_debounce_at: None,
            global_search_focus_once: false,
            phone_lookup_input: String::new(),
            phone_lookup_loading: false,
            phone_lookup_result: None,
            phone_lookup_error: None,
            show_info_panel: false,
            info_tab: ConvInfoTab::PhotoVideo,
            conv_media_cache: HashMap::new(),
            conv_media_lru: VecDeque::new(),
            conv_media_loading: HashSet::new(),
            conv_media_notes: HashMap::new(),
            group_members_cache: HashMap::new(),
            group_members_lru: VecDeque::new(),
            group_members_loading: HashSet::new(),
            group_members_error: HashMap::new(),
            group_member_filter: String::new(),
            map_modal: None,
            map_search_req_id: 0,
            forward_modal: None,
            group_call_modal: None,
            call_available: false,
            in_call: false,
            call_status_text: String::new(),
            toast: None,
            lightbox: None,
            scroll_to_bottom_once: false,
            show_sticker_picker: false,
            active_sticker_cate: 10130,
            sticker_packs: HashMap::new(),
            sticker_packs_loading: HashSet::new(),
            sticker_packs_error: HashMap::new(),
            search_query: String::new(),
            conv_filter: ConvFilter::All,
            draft_text: String::new(),
            drafts_by_conv: HashMap::new(),
            ime_composing: false,
            reply_target: None,
            staged_photo: None,
            send_error: None,
            upload_status: None,
            last_typing_sent: Instant::now() - Duration::from_secs(10),
            seen_sent: HashSet::new(),
            seen_sent_order: VecDeque::new(),
            theme: ThemePreset::PastelAura,
            show_theme_modal: false,
            show_logs: false,
            logs: Vec::new(),
            pending_update,
            show_update_modal: false,
            update_banner_dismissed: false,
            update_state: UpdateUiState::Idle,
            update_release: None,
            update_install_mode: InstallMode::Portable,
            ai_addon_available: false,
            ai_addon_path: None,
            ai_adjacent_path: None,
            ai_settings: AiAddonSettings::default(),
            ai_draft_settings: AiAddonSettings::default(),
            ai_addon_asset: None,
            ai_addon_checking: false,
            ai_addon_downloading: None,
            ai_addon_dl_error: None,
            ai_messages: Vec::new(),
            ai_models: Vec::new(),
            ai_models_loading: false,
            ai_models_error: None,
            ai_mode: AiChatMode::Chat,
            ai_draft: String::new(),
            ai_attachment_path: None,
            ai_attachment_name: String::new(),
            ai_target_lang: "Tiếng Việt".to_string(),
            ai_export_format: "docx".to_string(),
            ai_export_filename: String::new(),
            ai_status_line: String::new(),
            ai_active_req_id: None,
            ai_next_req_id: 1,
            show_ai_modal: false,
            ai_show_api_key: false,
            ai_prompt_auto_shown: true,
            ai_header_key_draft: String::new(),
            ai_header_val_draft: String::new(),
            ai_config_paste_draft: String::new(),
            ai_config_paste_error: None,
            ai_send_modal: None,
            file_download_status: None,
            file_download_next_req_id: 1,
            pin_state: default_pin_status_snapshot(),
            pin_unlock_input: String::new(),
            pin_unlock_error: None,
            pin_forgot_confirm: false,
            show_pin_modal: false,
            pin_setup_current: String::new(),
            pin_setup_new: String::new(),
            pin_setup_confirm: String::new(),
            pin_setup_show_digits: false,
            pin_setup_error: None,
            pin_slider_idx: preset_index_for_secs(DEFAULT_AUTO_LOCK_SECS),
            last_user_activity: Instant::now(),
            pin_auto_lock_sent: false,
            pin_cooldown_synced_at: Instant::now(),
            ram: RamStats {
                private_mb: 48.0,
                working_set_mb: 64.0,
            },
            last_ram_sample: Instant::now(),
        };
        (app, event_tx, cmd_rx)
    }

    fn save_notification_settings(&self) {
        if let Some(notifier) = &self.notifier {
            notifier.set_notifications_enabled(self.notification_settings.enabled);
            self.notification_settings.save();
        }
    }

    fn resolve_notify_payload(
        &self,
        category: NotificationCategory,
        conv_id: &str,
        title: String,
        body: String,
    ) -> Option<(String, String)> {
        let cid = if conv_id.trim().is_empty() {
            None
        } else {
            Some(conv_id.trim())
        };
        if !self.notification_settings.should_notify(
            category,
            cid,
            self.selected_conv_id.as_deref(),
            self.was_window_focused,
        ) {
            return None;
        }
        if self.is_pin_locked() {
            return Some((
                "LVZ (Đang khóa)".to_string(),
                "Có tin nhắn mới — mở khóa PIN để xem chi tiết.".to_string(),
            ));
        }
        if !self.notification_settings.show_preview {
            let hidden = match category {
                NotificationCategory::IncomingCall => "Bạn có cuộc gọi Zalo đến",
                NotificationCategory::GroupMessage => "Có tin nhắn nhóm mới",
                NotificationCategory::DirectMessage => "Có tin nhắn mới",
            };
            return Some(("LVZ".to_string(), hidden.to_string()));
        }
        Some((title, body))
    }

    fn apply_tray_actions(&mut self, ctx: &egui::Context, actions: &[TrayAction]) {
        for action in actions {
            match action {
                TrayAction::ToggleNotifications => {
                    self.notification_settings.enabled = !self.notification_settings.enabled;
                    self.save_notification_settings();
                    ctx.request_repaint();
                }
                TrayAction::OpenNotificationSettings => {
                    if !self.is_pin_locked() && self.auth_phase == AuthPhase::Authenticated {
                        self.show_notification_modal = true;
                        ctx.request_repaint();
                    }
                }
            }
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, preset: ThemePreset) {
        self.theme = preset;
        preset.save();
        self.apply_theme(ctx);
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        ctx.set_visuals(build_theme_visuals(self.theme.spec()));
    }

    fn open_external_url(&mut self, url: &str) {
        if let Err(err) = open_safe_http_url(url) {
            self.toast = Some((err, true, Instant::now()));
        }
    }

    fn any_modal_open(&self) -> bool {
        self.lightbox.is_some()
            || self.map_modal.is_some()
            || self.forward_modal.is_some()
            || self.group_call_modal.is_some()
            || self.ai_send_modal.is_some()
            || self.show_global_search
            || self.show_accounts_modal
            || self.show_theme_modal
            || self.show_notification_modal
            || self.show_update_modal
            || self.show_ai_modal
            || self.show_pin_modal
    }

    fn is_pin_locked(&self) -> bool {
        self.pin_state.enabled && self.pin_state.locked
    }

    fn effective_pin_cooldown_secs(&self) -> u32 {
        if self.pin_state.cooldown_remaining_secs == 0 {
            return 0;
        }
        let elapsed = self.pin_cooldown_synced_at.elapsed().as_secs();
        self.pin_state
            .cooldown_remaining_secs
            .saturating_sub(elapsed.min(u64::from(u32::MAX)) as u32)
    }

    fn clear_pin_setup_inputs(&mut self) {
        self.pin_setup_current.clear();
        self.pin_setup_new.clear();
        self.pin_setup_confirm.clear();
        self.pin_setup_show_digits = false;
        self.pin_setup_error = None;
    }

    fn open_pin_settings_modal(&mut self) {
        self.clear_pin_setup_inputs();
        self.pin_slider_idx = preset_index_for_secs(self.pin_state.auto_lock_secs);
        self.show_pin_modal = true;
    }

    fn clear_transient_state_for_lock(&mut self, ctx: &egui::Context) {
        self.show_emoji_picker = false;
        self.show_sticker_picker = false;
        self.open_reaction_menu_id = None;
        self.open_more_menu_id = None;
        self.show_notification_modal = false;
        self.show_pin_modal = false;
        self.clear_pin_setup_inputs();
        self.pin_unlock_input.clear();
        self.pin_unlock_error = None;
        self.pin_forgot_confirm = false;
        ctx.memory_mut(|m| m.close_popup());
    }

    fn trigger_update_check_if_needed(&mut self) {
        if matches!(
            self.update_state,
            UpdateUiState::Idle | UpdateUiState::Error(_)
        ) {
            self.update_state = UpdateUiState::Checking;
            let _ = self
                .worker
                .tx
                .send(UiCommand::CheckForUpdates { manual: true });
        }
    }

    fn trigger_call_for_conv(&mut self, conv: &Conversation, is_video: bool) {
        if conv.peer_id.is_empty()
            || conv.peer_id == self.logged_uid
            || conv.name == "Cloud của tôi"
        {
            self.toast = Some((
                "Không thể thực hiện cuộc gọi cho hội thoại này.".to_string(),
                true,
                Instant::now(),
            ));
            return;
        }
        if !self.call_available {
            self.toast = Some((
                "Chưa tìm thấy ZaloCall.exe — hãy cài đặt Zalo PC để sử dụng nghe gọi."
                    .to_string(),
                true,
                Instant::now(),
            ));
            return;
        }
        if self.in_call {
            self.toast = Some(("Đang trong một cuộc gọi khác.".to_string(), true, Instant::now()));
            return;
        }
        if conv.is_group {
            let mut selected_uids = HashSet::new();
            let mut preselected = false;
            if let Some((_, members)) = self.group_members_cache.get(&conv.id) {
                let others: Vec<&GroupMemberItem> = members
                    .iter()
                    .filter(|m| !m.uid.is_empty() && m.uid != self.logged_uid)
                    .collect();
                if others.len() <= 7 {
                    for m in others {
                        selected_uids.insert(m.uid.clone());
                    }
                }
                preselected = true;
            } else if !self.group_members_loading.contains(&conv.id) {
                self.group_members_loading.insert(conv.id.clone());
                let _ = self.worker.tx.send(UiCommand::LoadGroupMembers {
                    conv_id: conv.id.clone(),
                    peer_id: conv.peer_id.clone(),
                });
            }
            self.group_call_modal = Some(GroupCallModalState {
                conv_id: conv.id.clone(),
                peer_id: conv.peer_id.clone(),
                conv_name: conv.name.clone(),
                is_video,
                selected_uids,
                preselected,
            });
        } else {
            let _ = self.worker.tx.send(UiCommand::StartCall {
                conv_id: conv.id.clone(),
                peer_id: conv.peer_id.clone(),
                is_video,
            });
        }
    }

    fn refresh_accounts_modal_cache(&mut self) {
        self.cached_profiles = Storage::list_profiles();
        self.recently_launched_profiles
            .retain(|_, ts| ts.elapsed() < Duration::from_secs(60));
        self.new_profile_input = compute_next_profile_name(
            &self.cached_profiles,
            self.active_profile.as_deref(),
            &self.recently_launched_profiles,
        );
    }

    fn record_failed_image(&mut self, url: String, reason: String) {
        let clean = url.trim().to_string();
        if clean.is_empty() {
            return;
        }
        let already = self.failed_images.contains(&clean);
        if already {
            self.failed_images_order.retain(|u| u != &clean);
        }
        self.failed_image_reasons.insert(clean.clone(), reason);
        self.failed_images.insert(clean.clone());
        self.failed_images_order.push_back(clean);
        while self.failed_images_order.len() > MAX_FAILED_IMAGES_CACHE {
            if let Some(old) = self.failed_images_order.pop_front() {
                self.failed_images.remove(&old);
                self.failed_image_reasons.remove(&old);
            }
        }
    }

    fn clear_failed_image(&mut self, url: &str) {
        let clean = url.trim();
        if clean.is_empty() {
            return;
        }
        if self.failed_images.remove(clean) {
            self.failed_images_order.retain(|u| u != clean);
        }
        self.failed_image_reasons.remove(clean);
    }

    fn record_seen_sent(&mut self, msg_id: String) -> bool {
        if !self.seen_sent.insert(msg_id.clone()) {
            return false;
        }
        self.seen_sent_order.push_back(msg_id);
        while self.seen_sent_order.len() > MAX_SEEN_SENT_CACHE {
            if let Some(old) = self.seen_sent_order.pop_front() {
                self.seen_sent.remove(&old);
            }
        }
        true
    }

    fn record_expanded_link(&mut self, key: String) {
        if self.expanded_links.insert(key.clone()) {
            self.expanded_links_order.push_back(key);
            while self.expanded_links_order.len() > MAX_EXPANDED_LINKS_CACHE {
                if let Some(old) = self.expanded_links_order.pop_front() {
                    self.expanded_links.remove(&old);
                }
            }
        }
    }

    fn record_history_note(&mut self, conv_id: String, note: String) {
        if self.history_notes.contains_key(&conv_id) {
            self.history_notes_order.retain(|k| k != &conv_id);
        }
        self.history_notes.insert(conv_id.clone(), note);
        self.history_notes_order.push_back(conv_id);
        while self.history_notes_order.len() > MAX_HISTORY_NOTES_CACHE {
            if let Some(old) = self.history_notes_order.pop_front() {
                self.history_notes.remove(&old);
            }
        }
    }

    fn touch_messages_lru(&mut self, conv_id: &str) {
        self.messages_lru.retain(|k| k != conv_id);
        self.messages_lru.push_back(conv_id.to_string());
        let max_total = MAX_MESSAGES_CONVS_CACHE + usize::from(self.selected_conv_id.is_some());
        let limit = self.messages_lru.len();
        let mut scanned = 0usize;
        while self.messages_by_conv.len() > max_total && scanned < limit {
            scanned += 1;
            let Some(front) = self.messages_lru.pop_front() else {
                break;
            };
            if self.selected_conv_id.as_deref() == Some(front.as_str()) {
                self.messages_lru.push_back(front);
            } else {
                self.messages_by_conv.remove(&front);
            }
        }
    }

    fn invalidate_conv_media_for_msg(&mut self, conv_id: &str, kinds: &[ConvMediaKind]) {
        let mut active_tab_affected = false;
        let active_kind = match self.info_tab {
            ConvInfoTab::PhotoVideo => Some(ConvMediaKind::PhotoVideo),
            ConvInfoTab::File => Some(ConvMediaKind::File),
            ConvInfoTab::Link => Some(ConvMediaKind::Link),
            ConvInfoTab::Location => Some(ConvMediaKind::Location),
            ConvInfoTab::Members => None,
        };
        for &kind in kinds {
            let key = (conv_id.to_string(), kind);
            self.conv_media_cache.remove(&key);
            self.conv_media_lru.retain(|k| k != &key);
            self.conv_media_notes.remove(&key);
            if self.show_info_panel
                && self.selected_conv_id.as_deref() == Some(conv_id)
                && active_kind == Some(kind)
            {
                active_tab_affected = true;
            }
        }
        if active_tab_affected {
            if let Some(kind) = active_kind {
                if let Some(conv) = self.conversations.iter().find(|c| c.id == conv_id).cloned() {
                    self.request_conv_media(&conv, kind, false);
                }
            }
        }
    }

    fn open_chat_search(&mut self) {
        self.show_chat_search = true;
        self.chat_search_focus_once = true;
    }

    fn close_chat_search(&mut self) {
        self.show_chat_search = false;
        self.chat_search_query.clear();
        self.chat_search_kind = None;
        self.chat_search_hits.clear();
        self.chat_search_index = 0;
        self.chat_search_loading = false;
        self.chat_search_req_id = self.chat_search_req_id.wrapping_add(1);
        self.chat_search_debounce_at = None;
        self.chat_search_focus_once = false;
    }

    fn open_global_search(&mut self) {
        self.show_global_search = true;
        self.global_search_focus_once = true;
    }

    fn close_global_search(&mut self) {
        self.show_global_search = false;
        self.global_search_debounce_at = None;
        self.global_search_focus_once = false;
    }

    fn request_image_once(&mut self, url: &str, is_avatar: bool) {
        let clean = url.trim();
        if clean.is_empty() || !is_safe_http_url(clean) || self.failed_images.contains(clean) {
            return;
        }
        let already = if is_avatar {
            self.avatar_textures.contains_key(clean)
        } else if is_osm_tile_url(clean) {
            self.osm_textures.contains_key(clean)
        } else {
            self.media_textures.contains_key(clean)
        };
        if already {
            return;
        }
        let key = format!("{}:{clean}", if is_avatar { "a" } else { "m" });
        if self.requested_images.insert(key) {
            let _ = self.worker.tx.send(UiCommand::FetchImage {
                url: clean.to_string(),
                is_avatar,
            });
        }
    }

    fn retry_failed_media(&mut self, thumb_url: &str, file_url: &str, is_video: bool) {
        let mut cands: Vec<&str> = Vec::with_capacity(2);
        for raw in [thumb_url.trim(), file_url.trim()] {
            if is_safe_http_url(raw) {
                self.clear_failed_image(raw);
                self.requested_images.remove(&format!("m:{raw}"));
                if (!is_video || cands.is_empty()) && !cands.contains(&raw) {
                    cands.push(raw);
                }
            }
        }
        let chosen = cands
            .iter()
            .copied()
            .find(|u| !is_jxl_url(u))
            .or_else(|| cands.first().copied());
        if let Some(u) = chosen {
            self.request_image_once(u, false);
        }
    }

    fn upsert_conv_message(&mut self, msg: ChatMessage) -> bool {
        let conv_id = msg.conv_id.clone();
        let (inserted, merged) = {
            let arc_list = self
                .messages_by_conv
                .entry(conv_id.clone())
                .or_default();
            let list = Arc::make_mut(arc_list);
            if !msg.msg_id.starts_with("local-") && !msg.cli_msg_id.is_empty() {
                list.retain(|m| !(m.msg_id.starts_with("local-") && m.cli_msg_id == msg.cli_msg_id));
            }
            if let Some(existing) = list.iter_mut().find(|m| {
                m.msg_id == msg.msg_id
                    || (!msg.cli_msg_id.is_empty() && m.cli_msg_id == msg.cli_msg_id)
            }) {
                let mut changed = false;
                if existing.msg_id.starts_with("local-")
                    && !msg.msg_id.starts_with("local-")
                    && !msg.msg_id.is_empty()
                {
                    existing.msg_id = msg.msg_id.clone();
                    changed = true;
                }
                let new_thumb = msg.thumb_url.trim();
                let old_thumb = existing.thumb_url.trim().to_string();
                if !new_thumb.is_empty()
                    && (old_thumb.is_empty()
                        || is_local_media_url(&old_thumb)
                        || (is_jxl_url(&old_thumb) && !is_jxl_url(new_thumb)))
                    && old_thumb != new_thumb
                {
                    existing.thumb_url = new_thumb.to_string();
                    changed = true;
                }
                let new_file = msg.file_url.trim();
                let old_file = existing.file_url.trim().to_string();
                if !new_file.is_empty()
                    && (old_file.is_empty()
                        || is_local_media_url(&old_file)
                        || (old_file == old_thumb && new_file != new_thumb))
                    && old_file != new_file
                {
                    existing.file_url = new_file.to_string();
                    changed = true;
                }
                if existing.content.trim().is_empty() && !msg.content.trim().is_empty() {
                    existing.content = msg.content;
                    changed = true;
                }
                if existing.quote_preview.trim().is_empty() && !msg.quote_preview.trim().is_empty() {
                    existing.quote_preview = msg.quote_preview;
                    changed = true;
                }
                if existing.reactions.trim().is_empty() && !msg.reactions.trim().is_empty() {
                    existing.reactions = msg.reactions;
                    changed = true;
                }
                if existing.timestamp_ms <= 0 && msg.timestamp_ms > 0 {
                    existing.timestamp_ms = msg.timestamp_ms;
                    changed = true;
                }
                (false, changed)
            } else {
                list.push(msg);
                list.sort_by(|a, b| {
                    a.timestamp_ms
                        .cmp(&b.timestamp_ms)
                        .then_with(|| compare_zalo_msg_id(&a.msg_id, &b.msg_id))
                });
                if list.len() > MAX_MESSAGES_PER_CONV {
                    let excess = list.len() - MAX_MESSAGES_PER_CONV;
                    list.drain(..excess);
                }
                (true, false)
            }
        };
        if inserted || merged {
            self.fonts_dirty = true;
            self.touch_messages_lru(&conv_id);
        }
        inserted
    }

    fn drain_picker_results(&mut self) {
        while let Ok(res) = self.picker_rx.try_recv() {
            match res {
                PickerResult::Photo {
                    conv_id,
                    peer_id,
                    is_group,
                    filename,
                    bytes,
                    width,
                    height,
                } => {
                    let _ = self.worker.tx.send(UiCommand::SendPhotoBytes {
                        conv_id,
                        peer_id,
                        is_group,
                        filename,
                        bytes,
                        width,
                        height,
                        caption: String::new(),
                    });
                }
                PickerResult::File {
                    conv_id,
                    peer_id,
                    is_group,
                    path,
                } => {
                    let _ = self.worker.tx.send(UiCommand::SendFilePath {
                        conv_id,
                        peer_id,
                        is_group,
                        path,
                    });
                }
                PickerResult::LightboxSaved { result } => match result {
                    Ok(Some(path)) => {
                        let fname = path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        let msg = format!("Đã lưu: {fname}");
                        if let Some(lb) = &mut self.lightbox {
                            lb.status_note = Some(msg.clone());
                            lb.error = None;
                        }
                        self.toast = Some((msg, false, Instant::now()));
                    }
                    Ok(None) => {
                        if let Some(lb) = &mut self.lightbox {
                            lb.status_note = None;
                        }
                    }
                    Err(e) => {
                        if let Some(lb) = &mut self.lightbox {
                            lb.status_note = None;
                            lb.error = Some(e.clone());
                        }
                        self.toast = Some((e, true, Instant::now()));
                    }
                },
                PickerResult::AiAttachmentPicked { path } => {
                    let fname = path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| "file".to_string());
                    self.ai_attachment_name = fname.clone();
                    self.ai_attachment_path = Some(path);
                    if !matches!(self.ai_mode, AiChatMode::ReadFile | AiChatMode::TranslateFile) {
                        self.ai_mode = AiChatMode::ReadFile;
                    }
                    self.toast = Some((format!("Đã đính kèm cho AI: {fname}"), false, Instant::now()));
                }
                PickerResult::AiAddonExePicked { path } => {
                    let _ = self.worker.tx.send(UiCommand::UseLocalAiAddonPath { path });
                }
                PickerResult::AiFileSaved { result } => match result {
                    Ok(Some(path)) => {
                        let fname = path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        self.toast = Some((format!("Đã lưu tệp AI: {fname}"), false, Instant::now()));
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.toast = Some((e, true, Instant::now()));
                    }
                },
                PickerResult::Error(e) => {
                    self.upload_status = None;
                    self.send_error = Some(e);
                }
            }
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        let is_window_focused = ctx.input(|i| i.focused && i.viewport().minimized != Some(true));
        if !self.was_window_focused
            && is_window_focused
            && self.auth_phase == AuthPhase::Authenticated
            && !self.is_pin_locked()
        {
            if let Some(conv_id) = self.selected_conv_id.clone() {
                let mut had_unread = false;
                let mut conv_meta = None;
                if let Some(c) = self.conversations.iter_mut().find(|c| c.id == conv_id) {
                    if c.unread_count > 0 {
                        c.unread_count = 0;
                        had_unread = true;
                        conv_meta = Some((c.peer_id.clone(), c.is_group));
                    }
                }
                if had_unread {
                    let _ = self.worker.tx.send(UiCommand::MarkRead {
                        conv_id: conv_id.clone(),
                    });
                    if let Some((peer_id, is_group)) = conv_meta {
                        let last_peer_msg = self.messages_by_conv.get(&conv_id).and_then(|arc| {
                            arc.iter().rev().find(|m| !m.is_self && !m.msg_id.is_empty()).cloned()
                        });
                        if let Some(m) = last_peer_msg {
                            if self.record_seen_sent(m.msg_id.clone()) {
                                let _ = self.worker.tx.send(UiCommand::SendSeen {
                                    conv_id,
                                    peer_id,
                                    is_group,
                                    msg_id: m.msg_id,
                                    cli_msg_id: m.cli_msg_id,
                                    sender_id: m.sender_id,
                                    msg_type: m.msg_type,
                                });
                            }
                        }
                    }
                }
            }
        }
        self.was_window_focused = is_window_focused;

        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                AppEvent::Log(line) => {
                    self.logs.push(line);
                    if self.logs.len() > MAX_LOGS_CACHE {
                        let excess = self.logs.len() - MAX_LOGS_CACHE;
                        self.logs.drain(..excess);
                    }
                }
                AppEvent::AuthPhaseChanged(phase) => {
                    self.auth_phase = phase;
                }
                AppEvent::QrImageReady { png_bytes } => {
                    if let Ok(img) = image::load_from_memory(&png_bytes) {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        let color_img = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                        self.qr_texture = Some(ctx.load_texture(
                            "zalo-qr-code",
                            color_img,
                            TextureOptions::NEAREST,
                        ));
                    }
                }
                AppEvent::LoggedIn {
                    uid,
                    display_name,
                    avatar_url,
                } => {
                    self.logged_uid = uid;
                    self.logged_name = display_name;
                    if !avatar_url.is_empty() {
                        self.self_avatar_url = avatar_url.clone();
                        self.request_image_once(&avatar_url, true);
                    }
                    self.auth_phase = AuthPhase::Authenticated;
                    self.qr_texture = None;
                    if !self.ai_addon_available
                        && !self.ai_settings.prompt_dismissed
                        && !self.ai_prompt_auto_shown
                    {
                        self.ai_prompt_auto_shown = true;
                        self.show_ai_modal = true;
                    }
                }
                AppEvent::SelfProfileUpdated {
                    display_name,
                    avatar_url,
                } => {
                    if !display_name.is_empty() {
                        self.logged_name = display_name;
                    }
                    if !avatar_url.is_empty() {
                        self.self_avatar_url = avatar_url.clone();
                        self.request_image_once(&avatar_url, true);
                    }
                }
                AppEvent::SyncStatusChanged(st) => {
                    self.sync_status = st;
                }
                AppEvent::MobileSyncProgress { active, message } => {
                    self.mobile_sync_active = active;
                    self.mobile_sync_banner = message;
                }
                AppEvent::ConversationsLoaded(convs) => {
                    self.conversations = convs;
                    self.fonts_dirty = true;
                    let current_missing = self
                        .selected_conv_id
                        .as_ref()
                        .is_none_or(|cur| !self.conversations.iter().any(|c| &c.id == cur));
                    if current_missing {
                        if let Some(best_id) = self
                            .conversations
                            .iter()
                            .find(|c| c.last_ts > 0)
                            .or_else(|| self.conversations.first())
                            .map(|c| c.id.clone())
                        {
                            self.select_conversation(best_id);
                        } else {
                            self.selected_conv_id = None;
                        }
                    }
                }
                AppEvent::ConversationUpdated(updated) => {
                    if let Some(existing) =
                        self.conversations.iter_mut().find(|c| c.id == updated.id)
                    {
                        *existing = updated.clone();
                    } else {
                        self.conversations.push(updated.clone());
                    }
                    self.conversations.sort_by(|a, b| {
                        b.is_pinned
                            .cmp(&a.is_pinned)
                            .then_with(|| b.last_ts.cmp(&a.last_ts))
                            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    });
                    self.fonts_dirty = true;
                    if !updated.avatar_url.is_empty() {
                        self.request_image_once(&updated.avatar_url, true);
                    }
                }
                AppEvent::MessagesLoaded { conv_id, mut messages } => {
                    if self.viewing_history_window_conv.as_deref() != Some(conv_id.as_str()) {
                        for m in &mut messages {
                            if m.thumb_url.trim().is_empty() && m.file_url.trim().is_empty() {
                                let local_key = format!("local://photo/{}", m.msg_id);
                                if self.media_textures.contains_key(&local_key) {
                                    m.thumb_url = local_key;
                                }
                            }
                        }
                        self.messages_by_conv
                            .insert(conv_id.clone(), Arc::new(messages));
                        self.touch_messages_lru(&conv_id);
                        self.fonts_dirty = true;
                    }
                }
                AppEvent::HistoryLoadDone { conv_id, added: _, note } => {
                    self.history_loading_convs.remove(&conv_id);
                    self.record_history_note(conv_id, note);
                }
                AppEvent::IncomingMessage(msg) => {
                    let conv_id = msg.conv_id.clone();
                    let is_selected = self.selected_conv_id.as_deref() == Some(conv_id.as_str());
                    let is_self = msg.is_self;
                    let msg_id = msg.msg_id.clone();
                    let cli_msg_id = msg.cli_msg_id.clone();
                    let sender_id = msg.sender_id.clone();
                    let msg_type = msg.msg_type.clone();
                    let media_kinds = message_media_kinds(&msg);
                    let is_pin_locked = self.is_pin_locked();
                    let mark_unread =
                        (!is_selected || !is_window_focused || is_pin_locked) && !is_self;
                    self.bump_conversation_with_msg(&msg, mark_unread);
                    if self.viewing_history_window_conv.as_deref() != Some(conv_id.as_str()) {
                        self.upsert_conv_message(msg);
                    }
                    if !media_kinds.is_empty() {
                        self.invalidate_conv_media_for_msg(&conv_id, &media_kinds);
                    }
                    if !is_pin_locked && is_selected && is_window_focused {
                        let _ = self.worker.tx.send(UiCommand::MarkRead {
                            conv_id: conv_id.clone(),
                        });
                        if !is_self && self.record_seen_sent(msg_id.clone()) {
                            if let Some(conv) =
                                self.conversations.iter().find(|c| c.id == conv_id)
                            {
                                let _ = self.worker.tx.send(UiCommand::SendSeen {
                                    conv_id,
                                    peer_id: conv.peer_id.clone(),
                                    is_group: conv.is_group,
                                    msg_id,
                                    cli_msg_id,
                                    sender_id,
                                    msg_type,
                                });
                            }
                        }
                    }
                }
                AppEvent::MessageSent(msg) => {
                    self.send_error = None;
                    let conv_id = msg.conv_id.clone();
                    if self.upload_status.as_ref().is_some_and(|(cid, _)| cid == &conv_id) {
                        self.upload_status = None;
                    }
                    let media_kinds = message_media_kinds(&msg);
                    self.bump_conversation_with_msg(&msg, false);
                    if self.viewing_history_window_conv.as_deref() == Some(conv_id.as_str()) {
                        self.viewing_history_window_conv = None;
                        self.jump_target_msg_id = None;
                        self.jump_pending_load = false;
                        self.load_around_req_id = self.load_around_req_id.wrapping_add(1);
                        self.scroll_to_bottom_once = true;
                        let _ = self.worker.tx.send(UiCommand::LoadLatestMessages {
                            conv_id: conv_id.clone(),
                        });
                    } else {
                        self.upsert_conv_message(msg);
                    }
                    if !media_kinds.is_empty() {
                        self.invalidate_conv_media_for_msg(&conv_id, &media_kinds);
                    }
                }
                AppEvent::MessageUpdated(updated) => {
                    self.fonts_dirty = true;
                    let conv_id = updated.conv_id.clone();
                    let mut invalidate_kinds = message_media_kinds(&updated);
                    let mut fallback_all_media =
                        updated.msg_type == "chat.undo" || updated.msg_type == "chat.delete";
                    if let Some(arc_list) = self.messages_by_conv.get_mut(&conv_id) {
                        let list = Arc::make_mut(arc_list);
                        if let Some(slot) = list.iter_mut().find(|m| {
                            m.msg_id == updated.msg_id
                                || (!updated.cli_msg_id.is_empty()
                                    && m.cli_msg_id == updated.cli_msg_id)
                        }) {
                            for k in message_media_kinds(slot) {
                                if !invalidate_kinds.contains(&k) {
                                    invalidate_kinds.push(k);
                                }
                            }
                            *slot = updated;
                            fallback_all_media = false;
                        }
                    }
                    if fallback_all_media && invalidate_kinds.is_empty() {
                        invalidate_kinds = vec![
                            ConvMediaKind::PhotoVideo,
                            ConvMediaKind::File,
                            ConvMediaKind::Link,
                            ConvMediaKind::Location,
                        ];
                    }
                    if !invalidate_kinds.is_empty() {
                        self.invalidate_conv_media_for_msg(&conv_id, &invalidate_kinds);
                    }
                }
                AppEvent::NotifyUser {
                    conv_id,
                    category,
                    title,
                    body,
                } => {
                    if let Some((final_title, final_body)) =
                        self.resolve_notify_payload(category, &conv_id, title, body)
                    {
                        if let Some(notifier) = &mut self.notifier {
                            notifier.notify_with_options(
                                &final_title,
                                &final_body,
                                self.notification_settings.play_sound,
                                self.notification_settings.flash_taskbar,
                            );
                        }
                    }
                }
                AppEvent::SendFailed { conv_id, error } => {
                    if self.upload_status.as_ref().is_some_and(|(cid, _)| cid == &conv_id) {
                        self.upload_status = None;
                    }
                    self.send_error = Some(error);
                }
                AppEvent::UploadStatus { conv_id, message } => {
                    self.upload_status = message.map(|m| (conv_id, m));
                }
                AppEvent::ImageReady {
                    url,
                    width,
                    height,
                    rgba,
                    is_avatar,
                } => {
                    let url = url.trim().to_string();
                    if url.is_empty() {
                        continue;
                    }
                    let color_img = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    self.clear_failed_image(&url);
                    if is_avatar {
                        let tex = ctx.load_texture(
                            format!("avt:{url}"),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        self.avatar_textures.insert(url.clone(), tex);
                        self.avatar_order.retain(|k| k != &url);
                        self.avatar_order.push_back(url);
                        while self.avatar_order.len() > MAX_AVATAR_CACHE {
                            if let Some(old) = self.avatar_order.pop_front() {
                                self.avatar_textures.remove(&old);
                                self.requested_images.remove(&format!("a:{old}"));
                            }
                        }
                    } else if is_osm_tile_url(&url) {
                        let tex = ctx.load_texture(
                            format!("osm:{url}"),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        let sz = Vec2::new(width as f32, height as f32);
                        self.osm_textures.insert(url.clone(), (tex, sz));
                        self.osm_order.retain(|k| k != &url);
                        self.osm_order.push_back(url);
                        while self.osm_order.len() > MAX_OSM_CACHE {
                            if let Some(old) = self.osm_order.pop_front() {
                                self.osm_textures.remove(&old);
                                self.requested_images.remove(&format!("m:{old}"));
                            }
                        }
                    } else {
                        let tex = ctx.load_texture(
                            format!("med:{url}"),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        let sz = Vec2::new(width as f32, height as f32);
                        self.media_textures.insert(url.clone(), (tex, sz));
                        self.media_order.retain(|k| k != &url);
                        self.media_order.push_back(url);
                        while self.media_order.len() > MAX_MEDIA_CACHE {
                            if let Some(old) = self.media_order.pop_front() {
                                self.media_textures.remove(&old);
                                self.requested_images.remove(&format!("m:{old}"));
                            }
                        }
                    }
                }
                AppEvent::ImageFailed { url, reason } => {
                    let url = url.trim().to_string();
                    self.requested_images.remove(&format!("a:{url}"));
                    self.requested_images.remove(&format!("m:{url}"));
                    self.record_failed_image(url, reason);
                }
                AppEvent::FullImageReady {
                    url,
                    width,
                    height,
                    rgba,
                } => {
                    let url = url.trim().to_string();
                    self.clear_failed_image(&url);
                    if let Some(lb) = &mut self.lightbox {
                        if let Some(cur) = lb.items.get_mut(lb.index) {
                            cur.failed_urls.remove(&url);
                        }
                        if lb.active_url.trim() == url && !url.is_empty() {
                            let color_img =
                                ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                            let tex = ctx.load_texture(
                                format!("lb:{url}"),
                                color_img,
                                TextureOptions::LINEAR,
                            );
                            let sz = Vec2::new(width as f32, height as f32);
                            lb.full_tex = Some(LightboxFullTex {
                                url,
                                tex,
                                size: sz,
                                width,
                                height,
                                rgba: Arc::new(rgba),
                            });
                            lb.loading = false;
                            lb.error = None;
                        }
                    }
                }
                AppEvent::FullImageFailed { url, error } => {
                    let url = url.trim().to_string();
                    if !url.is_empty() {
                        self.record_failed_image(url.clone(), error.clone());
                    }
                    let fallback = if let Some(lb) = &mut self.lightbox {
                        if lb.active_url.trim() == url {
                            lb.tried_urls.insert(url.clone());
                            if let Some(cur) = lb.items.get_mut(lb.index) {
                                cur.failed_urls.insert(url.clone());
                            }
                            let next_fb = lb
                                .items
                                .get(lb.index)
                                .and_then(|it| it.fallback_url_after_failure(&url, &lb.tried_urls));
                            if let Some(fb_url) = next_fb {
                                lb.tried_urls.insert(fb_url.clone());
                                lb.active_url = fb_url.clone();
                                lb.loading = true;
                                lb.error = None;
                                Some(fb_url)
                            } else {
                                lb.loading = false;
                                lb.error = Some(error);
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(fb_url) = fallback {
                        let _ = self
                            .worker
                            .tx
                            .send(UiCommand::FetchFullImage { url: fb_url });
                    }
                }
                AppEvent::StickerPackLoaded { cate_id, items } => {
                    self.sticker_packs_loading.remove(&cate_id);
                    self.sticker_packs_error.remove(&cate_id);
                    for item in items.iter().take(24) {
                        self.request_image_once(&item.preview_url, false);
                    }
                    self.sticker_packs.insert(cate_id, items);
                }
                AppEvent::StickerPackFailed { cate_id, error } => {
                    self.sticker_packs_loading.remove(&cate_id);
                    self.sticker_packs_error.insert(cate_id, error);
                }
                AppEvent::InChatSearchResults {
                    req_id,
                    conv_id,
                    query,
                    hits,
                } => {
                    if req_id == self.chat_search_req_id
                        && self.selected_conv_id.as_deref() == Some(conv_id.as_str())
                        && query == self.chat_search_query.trim()
                    {
                        self.chat_search_loading = false;
                        for hit in hits.iter().take(24) {
                            if is_visual_media_msg(hit) {
                                let thumb =
                                    best_preview_thumb_url(hit, &self.failed_images).to_string();
                                if !thumb.is_empty() {
                                    self.request_image_once(&thumb, false);
                                }
                            }
                        }
                        self.chat_search_hits = hits;
                        self.chat_search_index = 0;
                    }
                }
                AppEvent::GlobalSearchResults {
                    req_id,
                    query,
                    convs,
                    hits,
                } => {
                    if req_id == self.global_search_req_id
                        && query == self.global_search_query.trim()
                    {
                        self.global_search_loading = false;
                        for hit in hits.iter().take(24) {
                            if is_visual_media_msg(&hit.msg) {
                                let thumb =
                                    best_preview_thumb_url(&hit.msg, &self.failed_images)
                                        .to_string();
                                if !thumb.is_empty() {
                                    self.request_image_once(&thumb, false);
                                }
                            }
                        }
                        self.global_search_convs = convs;
                        self.global_search_hits = hits;
                    }
                }
                AppEvent::MessagesLoadedAround {
                    req_id,
                    conv_id,
                    messages,
                    target_msg_id,
                } => {
                    if req_id == self.load_around_req_id
                        && self.selected_conv_id.as_deref() == Some(conv_id.as_str())
                    {
                        self.messages_by_conv
                            .insert(conv_id.clone(), Arc::new(messages));
                        self.touch_messages_lru(&conv_id);
                        self.fonts_dirty = true;
                        self.jump_pending_load = false;
                        self.jump_target_msg_id = Some(target_msg_id.clone());
                        self.highlighted_msg = Some((target_msg_id, Instant::now()));
                        self.scroll_to_bottom_once = false;
                        self.viewing_history_window_conv = Some(conv_id);
                    }
                }
                AppEvent::ConversationMediaLoaded {
                    conv_id,
                    kind,
                    items,
                    total_in_conv,
                    remote_syncing,
                } => {
                    let key = (conv_id.clone(), kind);
                    if !remote_syncing {
                        self.conv_media_loading.remove(&key);
                    }
                    if kind == ConvMediaKind::PhotoVideo {
                        for it in items.iter().take(36) {
                            let thumb =
                                best_preview_thumb_url(it, &self.failed_images).to_string();
                            if !thumb.is_empty() {
                                self.request_image_once(&thumb, false);
                            }
                        }
                    }
                    let shown = items.len();
                    self.conv_media_cache.insert(key.clone(), Arc::new(items));
                    self.conv_media_lru.retain(|k| k != &key);
                    self.conv_media_lru.push_back(key.clone());
                    while self.conv_media_lru.len() > MAX_CONV_MEDIA_CACHE {
                        if let Some(old) = self.conv_media_lru.pop_front() {
                            self.conv_media_cache.remove(&old);
                            self.conv_media_notes.remove(&old);
                        }
                    }
                    if shown > 0 && total_in_conv > 0 {
                        let note = if shown >= 400 {
                            format!(
                                "Hiển thị {shown} mục mới nhất (trong {total_in_conv} tin nhắn)"
                            )
                        } else {
                            format!("{shown} mục cục bộ (trong {total_in_conv} tin nhắn)")
                        };
                        self.conv_media_notes.insert(key, note);
                    } else {
                        self.conv_media_notes.remove(&key);
                    }
                }
                AppEvent::GroupMembersLoaded {
                    conv_id,
                    total_members,
                    members,
                } => {
                    self.group_members_loading.remove(&conv_id);
                    for m in members.iter().take(40) {
                        if !m.avatar_url.is_empty() {
                            self.request_image_once(&m.avatar_url, true);
                        }
                    }
                    self.group_members_error.remove(&conv_id);
                    if !members.is_empty() || !self.group_members_cache.contains_key(&conv_id) {
                        if let Some(modal) = &mut self.group_call_modal {
                            if modal.conv_id == conv_id && !modal.preselected {
                                let others: Vec<&GroupMemberItem> = members
                                    .iter()
                                    .filter(|m| !m.uid.is_empty() && m.uid != self.logged_uid)
                                    .collect();
                                if others.len() <= 7 {
                                    modal.selected_uids.clear();
                                    for m in others {
                                        modal.selected_uids.insert(m.uid.clone());
                                    }
                                }
                                modal.preselected = true;
                            }
                        }
                        self.group_members_cache
                            .insert(conv_id.clone(), (total_members, Arc::new(members)));
                        self.group_members_lru.retain(|k| k != &conv_id);
                        self.group_members_lru.push_back(conv_id);
                        while self.group_members_lru.len() > MAX_GROUP_MEMBERS_CACHE {
                            if let Some(old) = self.group_members_lru.pop_front() {
                                self.group_members_cache.remove(&old);
                            }
                        }
                    }
                }
                AppEvent::GroupMembersFailed { conv_id, error } => {
                    self.group_members_loading.remove(&conv_id);
                    self.group_members_error.insert(conv_id, error);
                }
                AppEvent::PhoneLookupResult { phone: _, result } => {
                    self.phone_lookup_loading = false;
                    match result {
                        Ok(u) => {
                            if !u.avatar_url.is_empty() {
                                self.request_image_once(&u.avatar_url, true);
                            }
                            self.phone_lookup_result = Some(u);
                            self.phone_lookup_error = None;
                        }
                        Err(err) => {
                            self.phone_lookup_result = None;
                            self.phone_lookup_error = Some(err);
                        }
                    }
                }
                AppEvent::MapPlacesLoaded {
                    req_id,
                    query: _,
                    places,
                } => {
                    if req_id == self.map_search_req_id {
                        if let Some(mm) = &mut self.map_modal {
                            mm.searching = false;
                            match places {
                                Ok(hits) => {
                                    mm.place_results = hits;
                                    mm.error = None;
                                }
                                Err(err) => {
                                    mm.place_results.clear();
                                    mm.error = Some(err);
                                }
                            }
                        }
                    }
                }
                AppEvent::MessageRemoved { conv_id, msg_id } => {
                    let matches_id = |m: &ChatMessage| !msg_id.is_empty() && m.msg_id == msg_id;
                    if let Some(arc_list) = self.messages_by_conv.get_mut(&conv_id) {
                        Arc::make_mut(arc_list).retain(|m| !matches_id(m));
                    }
                    self.chat_search_hits.retain(|m| !matches_id(m));
                    self.global_search_hits
                        .retain(|h| !(h.conv_id == conv_id && matches_id(&h.msg)));
                    for ((cid, _), arc_items) in &mut self.conv_media_cache {
                        if cid == &conv_id {
                            Arc::make_mut(arc_items).retain(|m| !matches_id(m));
                        }
                    }
                    if self
                        .reply_target
                        .as_ref()
                        .is_some_and(|r| r.conv_id == conv_id && matches_id(r))
                    {
                        self.reply_target = None;
                    }
                    if self
                        .forward_modal
                        .as_ref()
                        .is_some_and(|fm| fm.msg.conv_id == conv_id && matches_id(&fm.msg))
                    {
                        self.forward_modal = None;
                    }
                    if !msg_id.is_empty() {
                        if let Some(mut lb) = self.lightbox.take() {
                            let same_target = |it: &LightboxItem| {
                                (it.conv_id.is_empty() || it.conv_id == conv_id)
                                    && it.msg_id == msg_id
                            };
                            let removed_before = lb.items[..lb.index.min(lb.items.len())]
                                .iter()
                                .filter(|it| same_target(it))
                                .count();
                            let active_removed = lb
                                .items
                                .get(lb.index)
                                .is_some_and(same_target);
                            lb.items.retain(|it| !same_target(it));
                            if !lb.items.is_empty() {
                                lb.index = lb
                                    .index
                                    .saturating_sub(removed_before)
                                    .min(lb.items.len() - 1);
                                let next_idx = lb.index;
                                self.lightbox = Some(lb);
                                if active_removed {
                                    self.switch_lightbox_index(next_idx);
                                }
                            }
                        }
                    }
                }
                AppEvent::ToastNotice { message, is_error } => {
                    self.toast = Some((message, is_error, Instant::now()));
                }
                AppEvent::CallStatusChanged {
                    available,
                    in_call,
                    summary,
                } => {
                    self.call_available = available;
                    self.in_call = in_call;
                    self.call_status_text = summary;
                }
                AppEvent::UpdateCheckStarted { manual } => {
                    if !matches!(
                        self.update_state,
                        UpdateUiState::Downloading { .. } | UpdateUiState::ReadyToInstall { .. }
                    ) && (manual || matches!(self.update_state, UpdateUiState::Idle | UpdateUiState::Error(_)))
                    {
                        self.update_state = UpdateUiState::Checking;
                    }
                }
                AppEvent::UpdateAvailable { release, manual } => {
                    let changed = self
                        .update_release
                        .as_ref()
                        .map(|r| r.version.as_str())
                        != Some(release.version.as_str());
                    if changed {
                        self.update_banner_dismissed = false;
                    }
                    let ver = release.version.clone();
                    let same_ready_or_downloading = matches!(
                        &self.update_state,
                        UpdateUiState::Downloading { .. }
                    ) || matches!(
                        &self.update_state,
                        UpdateUiState::ReadyToInstall { version, .. } if version == &ver
                    );
                    self.update_release = Some(*release);
                    if !same_ready_or_downloading {
                        self.update_state = UpdateUiState::Available;
                    }
                    if manual && !self.show_update_modal {
                        self.toast = Some((
                            format!("Có bản cập nhật mới LVZ v{ver}!"),
                            false,
                            Instant::now(),
                        ));
                    }
                }
                AppEvent::UpdateUpToDate {
                    current_version,
                    manual,
                } => {
                    self.update_release = None;
                    self.update_state = UpdateUiState::UpToDate {
                        checked_at: Local::now().format("%H:%M").to_string(),
                    };
                    if manual && !self.show_update_modal {
                        self.toast = Some((
                            format!("Bạn đang dùng phiên bản mới nhất (LVZ v{current_version})."),
                            false,
                            Instant::now(),
                        ));
                    }
                }
                AppEvent::UpdateCheckFailed { error, manual } => {
                    if manual || self.show_update_modal {
                        self.update_state = UpdateUiState::Error(error);
                    }
                }
                AppEvent::UpdateDownloadProgress { downloaded, total } => {
                    self.update_state = UpdateUiState::Downloading { downloaded, total };
                }
                AppEvent::UpdateReadyToInstall {
                    installer_path,
                    version,
                    sha256_verified,
                } => {
                    self.update_state = UpdateUiState::ReadyToInstall {
                        installer_path,
                        version: version.clone(),
                        sha256_verified,
                    };
                    self.show_update_modal = true;
                    self.toast = Some((
                        format!("Đã tải xong LVZ v{version} — sẵn sàng cài đặt!"),
                        false,
                        Instant::now(),
                    ));
                }
                AppEvent::UpdateDownloadFailed { error } => {
                    if error.contains("Đã hủy") && self.update_release.is_some() {
                        self.update_state = UpdateUiState::Available;
                        self.toast = Some((error, false, Instant::now()));
                    } else {
                        self.update_state = UpdateUiState::Error(error);
                    }
                }
                AppEvent::AiRuntimeBooted {
                    addon_installed,
                    addon_path,
                    adjacent_path,
                    settings,
                    history,
                } => {
                    self.ai_addon_available = addon_installed;
                    self.ai_addon_path = addon_path;
                    self.ai_adjacent_path = adjacent_path;
                    self.ai_settings = *settings;
                    self.ai_draft_settings = self.ai_settings.clone();
                    self.ai_messages = history;
                    if self.auth_phase == AuthPhase::Authenticated
                        && !self.ai_addon_available
                        && !self.ai_settings.prompt_dismissed
                        && !self.ai_prompt_auto_shown
                    {
                        self.ai_prompt_auto_shown = true;
                        self.show_ai_modal = true;
                    }
                }
                AppEvent::AiAddonAssetDiscovered { asset, manual } => {
                    self.ai_addon_checking = false;
                    self.ai_addon_asset = asset.map(|b| *b);
                    if manual && self.ai_addon_asset.is_none() {
                        self.toast = Some((
                            "Bản phát hành GitHub chưa có tệp LVZ-AI-*-x64.exe."
                                .to_string(),
                            false,
                            Instant::now(),
                        ));
                    }
                }
                AppEvent::AiAddonDownloadProgress { downloaded, total } => {
                    self.ai_addon_downloading = Some((downloaded, total));
                    self.ai_addon_dl_error = None;
                }
                AppEvent::AiAddonInstalled {
                    addon_path,
                    version,
                    sha256_verified,
                } => {
                    self.ai_addon_available = true;
                    self.ai_addon_path = Some(addon_path);
                    self.ai_addon_downloading = None;
                    self.ai_addon_dl_error = None;
                    self.ai_settings.enabled = true;
                    self.ai_draft_settings.enabled = true;
                    if !version.is_empty() {
                        self.ai_settings.installed_version = version.clone();
                        self.ai_draft_settings.installed_version = version;
                    }
                    let msg = if sha256_verified {
                        "Đã tải & xác minh SHA-256 gói Trợ lý AI thành công!"
                    } else {
                        "Đã kích hoạt gói Trợ lý AI thành công!"
                    };
                    self.toast = Some((msg.to_string(), false, Instant::now()));
                }
                AppEvent::AiAddonDownloadFailed { error } => {
                    self.ai_addon_downloading = None;
                    self.ai_addon_dl_error = Some(error.clone());
                    self.toast = Some((error, true, Instant::now()));
                }
                AppEvent::AiModelsLoaded { models } => {
                    self.ai_models_loading = false;
                    self.ai_models_error = None;
                    self.ai_models = models;
                }
                AppEvent::AiModelsFailed { error } => {
                    self.ai_models_loading = false;
                    self.ai_models_error = Some(error);
                }
                AppEvent::AiTaskStarted { record } => {
                    let mode_s = record.mode.clone();
                    let req_id_opt = parse_ai_req_id_from_msg_id(&record.id);
                    self.ai_messages.push(*record);
                    let ph_id = if let Some(rid) = req_id_opt {
                        self.ai_active_req_id = Some(rid);
                        format!("ai_stream_{rid}")
                    } else {
                        format!("ai_stream_{}", Local::now().timestamp_millis())
                    };
                    self.ai_messages.push(AiMessageRecord {
                        id: ph_id,
                        role: "assistant".to_string(),
                        mode: mode_s,
                        content: String::new(),
                        attachment_name: String::new(),
                        attachment_path: String::new(),
                        image_path: String::new(),
                        file_path: String::new(),
                        file_name: String::new(),
                        file_size: 0,
                        citations: Vec::new(),
                        timestamp_ms: Local::now().timestamp_millis(),
                        is_error: false,
                        streaming: true,
                    });
                }
                AppEvent::AiTaskStatus { req_id, message } => {
                    if self.ai_active_req_id.is_none() || self.ai_active_req_id == Some(req_id) {
                        self.ai_active_req_id = Some(req_id);
                        self.ai_status_line = message;
                    }
                }
                AppEvent::AiTaskDelta { req_id, delta } => {
                    let ph_id = format!("ai_stream_{req_id}");
                    if let Some(pos) = self
                        .ai_messages
                        .iter()
                        .rposition(|m| m.id == ph_id || (m.role == "assistant" && m.streaming))
                    {
                        self.ai_messages[pos].content.push_str(&delta);
                    } else {
                        self.ai_messages.push(AiMessageRecord {
                            id: ph_id,
                            role: "assistant".to_string(),
                            mode: self.ai_mode.as_rpc_str().to_string(),
                            content: delta,
                            attachment_name: String::new(),
                            attachment_path: String::new(),
                            image_path: String::new(),
                            file_path: String::new(),
                            file_name: String::new(),
                            file_size: 0,
                            citations: Vec::new(),
                            timestamp_ms: Local::now().timestamp_millis(),
                            is_error: false,
                            streaming: true,
                        });
                    }
                    self.ai_active_req_id = Some(req_id);
                }
                AppEvent::AiTaskCompleted { req_id, record } => {
                    let ph_id = format!("ai_stream_{req_id}");
                    if self.ai_active_req_id == Some(req_id) {
                        self.ai_active_req_id = None;
                        self.ai_status_line.clear();
                    }
                    let rec = *record;
                    if let Some(pos) = self
                        .ai_messages
                        .iter()
                        .rposition(|m| m.id == ph_id || (m.role == "assistant" && m.streaming))
                    {
                        self.ai_messages[pos] = rec;
                    } else {
                        self.ai_messages.push(rec);
                    }
                }
                AppEvent::AiTaskFailed { req_id, error } => {
                    let ph_id = format!("ai_stream_{req_id}");
                    if self.ai_active_req_id == Some(req_id) {
                        self.ai_active_req_id = None;
                        self.ai_status_line.clear();
                    }
                    if let Some(pos) = self
                        .ai_messages
                        .iter()
                        .rposition(|m| m.id == ph_id || (m.role == "assistant" && m.streaming))
                    {
                        let slot = &mut self.ai_messages[pos];
                        slot.id = format!("ai_err_{req_id}");
                        slot.content = error.clone();
                        slot.streaming = false;
                        slot.is_error = true;
                        slot.timestamp_ms = Local::now().timestamp_millis();
                    } else {
                        self.ai_messages.push(AiMessageRecord {
                            id: format!("ai_err_{req_id}"),
                            role: "assistant".to_string(),
                            mode: self.ai_mode.as_rpc_str().to_string(),
                            content: error.clone(),
                            attachment_name: String::new(),
                            attachment_path: String::new(),
                            image_path: String::new(),
                            file_path: String::new(),
                            file_name: String::new(),
                            file_size: 0,
                            citations: Vec::new(),
                            timestamp_ms: Local::now().timestamp_millis(),
                            is_error: true,
                            streaming: false,
                        });
                    }
                    self.toast = Some((error, true, Instant::now()));
                }
                AppEvent::AiHistoryCleared => {
                    self.ai_messages.clear();
                    self.ai_active_req_id = None;
                    self.ai_status_line.clear();
                    self.toast = Some(("Đã xóa lịch sử trò chuyện AI.".to_string(), false, Instant::now()));
                }
                AppEvent::FileDownloadProgress {
                    req_id,
                    filename,
                    downloaded,
                    total,
                } => {
                    self.file_download_status = Some(FileDownloadUiState::Downloading {
                        req_id,
                        filename,
                        downloaded,
                        total,
                    });
                }
                AppEvent::FileDownloadReadyForSaveAs {
                    req_id,
                    staged_path,
                    filename,
                    bytes,
                } => match pick_save_download_path(&filename, "Lưu tệp đính kèm") {
                    Ok(Some(dest_path)) => {
                        self.file_download_status = Some(FileDownloadUiState::Downloading {
                            req_id,
                            filename,
                            downloaded: bytes,
                            total: (bytes > 0).then_some(bytes),
                        });
                        let _ = self.worker.tx.send(UiCommand::FinalizeStagedDownload {
                            req_id,
                            staged_path,
                            dest_path,
                        });
                    }
                    Ok(None) => {
                        if self.file_download_status.as_ref().is_some_and(|s| {
                            matches!(s, FileDownloadUiState::Downloading { req_id: r, .. } if *r == req_id)
                        }) {
                            self.file_download_status = None;
                        }
                        self.toast = Some(("Đã hủy lưu tệp.".to_string(), false, Instant::now()));
                    }
                    Err(e) => {
                        self.file_download_status =
                            Some(FileDownloadUiState::Failed { error: e.clone() });
                        self.toast = Some((e, true, Instant::now()));
                    }
                },
                AppEvent::FileDownloadCompleted {
                    req_id,
                    path,
                    filename,
                    bytes,
                } => {
                    let is_stale = self.file_download_status.as_ref().is_some_and(|s| {
                        matches!(s, FileDownloadUiState::Downloading { req_id: active, .. } if *active != req_id)
                    });
                    if !is_stale {
                        self.file_download_status = Some(FileDownloadUiState::Completed {
                            path,
                            filename: filename.clone(),
                            bytes,
                        });
                    }
                    self.toast = Some((
                        format!("Đã tải xong: {filename}"),
                        false,
                        Instant::now(),
                    ));
                }
                AppEvent::FileDownloadFailed { req_id, error } => {
                    let is_stale = self.file_download_status.as_ref().is_some_and(|s| {
                        matches!(s, FileDownloadUiState::Downloading { req_id: active, .. } if *active != req_id)
                    });
                    if !is_stale {
                        self.file_download_status = Some(FileDownloadUiState::Failed {
                            error: error.clone(),
                        });
                    }
                    self.toast = Some((error, true, Instant::now()));
                }
                AppEvent::PinStateChanged(snap) => {
                    let was_recovery = self.pin_state.recovery_qr_active;
                    let now_locked = snap.enabled && snap.locked;
                    self.pin_state = snap;
                    self.pin_cooldown_synced_at = Instant::now();
                    self.pin_slider_idx = preset_index_for_secs(self.pin_state.auto_lock_secs);
                    if !self.pin_state.locked {
                        self.pin_auto_lock_sent = false;
                        self.last_user_activity = Instant::now();
                        self.pin_unlock_error = None;
                    }
                    if !self.pin_state.locked || !self.pin_state.enabled {
                        self.pin_unlock_input.clear();
                        self.pin_forgot_confirm = false;
                    }
                    if self.pin_state.recovery_qr_active && !was_recovery {
                        self.pin_unlock_error = None;
                        self.pin_unlock_input.clear();
                        self.pin_forgot_confirm = false;
                    }
                    if now_locked {
                        self.show_pin_modal = false;
                        self.clear_pin_setup_inputs();
                    }
                }
                AppEvent::PinVerifyFailed { error, state } => {
                    self.pin_state = state;
                    self.pin_cooldown_synced_at = Instant::now();
                    self.pin_slider_idx = preset_index_for_secs(self.pin_state.auto_lock_secs);
                    self.pin_unlock_error = Some(error);
                    self.pin_unlock_input.clear();
                }
                AppEvent::WsStatusChanged(st) => {
                    self.ws_status = st;
                }
                AppEvent::LoggedOut => {
                    self.conversations.clear();
                    self.messages_by_conv.clear();
                    self.messages_lru.clear();
                    self.selected_conv_id = None;
                    self.logged_uid.clear();
                    self.logged_name.clear();
                    self.self_avatar_url.clear();
                    self.sync_status.clear();
                    self.mobile_sync_active = false;
                    self.mobile_sync_banner.clear();
                    self.avatar_textures.clear();
                    self.avatar_order.clear();
                    self.media_textures.clear();
                    self.media_order.clear();
                    self.osm_textures.clear();
                    self.osm_order.clear();
                    self.requested_images.clear();
                    self.failed_images.clear();
                    self.failed_image_reasons.clear();
                    self.failed_images_order.clear();
                    self.seen_sent.clear();
                    self.seen_sent_order.clear();
                    self.draft_text.clear();
                    self.drafts_by_conv.clear();
                    self.ime_composing = false;
                    self.reply_target = None;
                    self.staged_photo = None;
                    self.send_error = None;
                    self.upload_status = None;
                    self.search_query.clear();
                    self.conv_filter = ConvFilter::All;
                    self.show_sticker_picker = false;
                    self.sticker_packs.clear();
                    self.sticker_packs_loading.clear();
                    self.sticker_packs_error.clear();
                    self.history_loading_convs.clear();
                    self.history_notes.clear();
                    self.history_notes_order.clear();
                    self.lightbox = None;
                    self.open_reaction_menu_id = None;
                    self.open_more_menu_id = None;
                    self.show_emoji_picker = false;
                    self.emoji_search.clear();
                    self.close_chat_search();
                    self.viewing_history_window_conv = None;
                    self.jump_target_msg_id = None;
                    self.jump_pending_load = false;
                    self.load_around_req_id = self.load_around_req_id.wrapping_add(1);
                    self.highlighted_msg = None;
                    self.close_global_search();
                    self.global_search_query.clear();
                    self.global_search_convs.clear();
                    self.global_search_hits.clear();
                    self.global_search_loading = false;
                    self.global_search_req_id = self.global_search_req_id.wrapping_add(1);
                    self.phone_lookup_input.clear();
                    self.phone_lookup_loading = false;
                    self.phone_lookup_result = None;
                    self.phone_lookup_error = None;
                    self.show_info_panel = false;
                    self.conv_media_cache.clear();
                    self.conv_media_lru.clear();
                    self.conv_media_loading.clear();
                    self.conv_media_notes.clear();
                    self.group_members_cache.clear();
                    self.group_members_lru.clear();
                    self.group_members_loading.clear();
                    self.group_members_error.clear();
                    self.group_member_filter.clear();
                    self.map_modal = None;
                    self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
                    self.forward_modal = None;
                    self.group_call_modal = None;
                    self.in_call = false;
                    self.call_status_text.clear();
                    self.toast = None;
                    self.file_download_status = None;
                    self.expanded_links.clear();
                    self.expanded_links_order.clear();
                    self.logs.clear();
                    self.fonts_dirty = false;
                    self.show_notification_modal = false;
                    self.notify_conv_filter.clear();
                    self.show_pin_modal = false;
                    self.clear_pin_setup_inputs();
                    self.pin_unlock_input.clear();
                    self.pin_unlock_error = None;
                    self.pin_forgot_confirm = false;
                    self.pin_auto_lock_sent = false;
                }
            }
        }

        let base_title = match &self.active_profile {
            Some(p) => format!("LVZ [{p}]"),
            None => "LVZ".to_string(),
        };
        let title = if self.is_pin_locked() {
            format!("{base_title} — Đã khóa PIN")
        } else {
            let total_unread: i32 = self.conversations.iter().map(|c| c.unread_count.max(0)).sum();
            let with_name =
                if !self.logged_name.is_empty() && self.auth_phase == AuthPhase::Authenticated {
                    format!("{base_title} — {}", self.logged_name)
                } else {
                    base_title
                };
            if total_unread > 0 {
                format!("({total_unread}) {with_name}")
            } else {
                with_name
            }
        };
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn bump_conversation_with_msg(&mut self, msg: &ChatMessage, inc_unread: bool) {
        self.fonts_dirty = true;
        let preview = if msg.msg_type == "chat.recommended" {
            format_link_sidebar_preview(&msg.content, &msg.file_url)
        } else {
            msg.content.clone()
        };
        if let Some(idx) = self.conversations.iter().position(|c| c.id == msg.conv_id) {
            let mut conv = self.conversations.remove(idx);
            if msg.timestamp_ms >= conv.last_ts {
                conv.last_message = preview;
                conv.last_ts = msg.timestamp_ms;
            }
            if inc_unread {
                conv.unread_count += 1;
            }
            self.conversations.push(conv);
        } else {
            let is_group = msg.conv_id.starts_with('g');
            let peer_id = msg.conv_id.trim_start_matches('g').to_string();
            let name = if msg.sender_name.is_empty() {
                msg.conv_id.clone()
            } else {
                msg.sender_name.clone()
            };
            self.conversations.push(Conversation {
                id: msg.conv_id.clone(),
                peer_id,
                name,
                is_group,
                is_pinned: false,
                last_message: preview,
                last_ts: msg.timestamp_ms,
                unread_count: if inc_unread { 1 } else { 0 },
                avatar_url: String::new(),
            });
        }
        self.conversations.sort_by(|a, b| {
            b.is_pinned
                .cmp(&a.is_pinned)
                .then_with(|| b.last_ts.cmp(&a.last_ts))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }

    /// Unified conversation switch used by `select_conversation`, `jump_to_message`, and
    /// `OpenDirectChatWithUser`: persists per-conversation draft text, drops staged photos &
    /// reply targets so media never leaks across chats, resets search/history/lightbox state,
    /// clears unread count in SQLite, and refreshes an open Info Drawer.
    fn switch_conversation(&mut self, conv_id: String) {
        let changing = self.selected_conv_id.as_deref() != Some(conv_id.as_str());
        if changing {
            if conv_id == AI_CONV_ID {
                self.show_info_panel = false;
            }
            if let Some(prev_id) = self.selected_conv_id.as_ref() {
                if prev_id != AI_CONV_ID {
                    if self.draft_text.trim().is_empty() {
                        self.drafts_by_conv.remove(prev_id);
                    } else {
                        self.drafts_by_conv
                            .insert(prev_id.clone(), std::mem::take(&mut self.draft_text));
                    }
                }
            }
            self.draft_text = if conv_id == AI_CONV_ID {
                String::new()
            } else {
                self.drafts_by_conv
                    .get(&conv_id)
                    .cloned()
                    .unwrap_or_default()
            };
            self.staged_photo = None;
            self.reply_target = None;
            self.ime_composing = false;
            self.send_error = None;
            self.open_reaction_menu_id = None;
            self.open_more_menu_id = None;
            self.close_chat_search();
            self.viewing_history_window_conv = None;
            self.jump_target_msg_id = None;
            self.jump_pending_load = false;
            self.load_around_req_id = self.load_around_req_id.wrapping_add(1);
            self.highlighted_msg = None;
            self.lightbox = None;
            self.selected_conv_id = Some(conv_id.clone());
            self.scroll_to_bottom_once = true;
            self.fonts_dirty = true;
        }
        if conv_id == AI_CONV_ID {
            return;
        }
        self.touch_messages_lru(&conv_id);
        let mut selected_conv = None;
        if let Some(c) = self.conversations.iter_mut().find(|c| c.id == conv_id) {
            c.unread_count = 0;
            selected_conv = Some(c.clone());
        }
        let _ = self.worker.tx.send(UiCommand::MarkRead {
            conv_id: conv_id.clone(),
        });
        if changing && self.show_info_panel {
            if let Some(conv) = selected_conv.as_ref() {
                self.load_active_info_tab(conv, false);
            }
        }
    }

    fn select_conversation(&mut self, conv_id: String) {
        self.switch_conversation(conv_id.clone());
        if conv_id == AI_CONV_ID {
            return;
        }
        self.viewing_history_window_conv = None;
        self.jump_target_msg_id = None;
        self.jump_pending_load = false;
        self.scroll_to_bottom_once = true;
        if let Some(conv) = self.conversations.iter().find(|c| c.id == conv_id).cloned() {
            let _ = self.worker.tx.send(UiCommand::LoadConversationHistory {
                conv_id,
                peer_id: conv.peer_id,
                is_group: conv.is_group,
            });
        }
    }

    fn trigger_in_chat_search(&mut self) {
        let Some(conv_id) = self.selected_conv_id.clone() else {
            return;
        };
        let q = self.chat_search_query.trim().to_string();
        if q.is_empty() && self.chat_search_kind.is_none() {
            self.chat_search_hits.clear();
            self.chat_search_index = 0;
            self.chat_search_loading = false;
            self.chat_search_req_id = self.chat_search_req_id.wrapping_add(1);
            return;
        }
        self.chat_search_req_id = self.chat_search_req_id.wrapping_add(1);
        self.chat_search_loading = true;
        let _ = self.worker.tx.send(UiCommand::SearchInConversation {
            req_id: self.chat_search_req_id,
            conv_id,
            query: q,
            media_filter: self.chat_search_kind,
        });
    }

    fn trigger_global_search(&mut self) {
        let q = self.global_search_query.trim().to_string();
        let allow_empty = matches!(
            self.global_search_scope,
            GlobalSearchScope::Media | GlobalSearchScope::Files | GlobalSearchScope::Links
        );
        if q.is_empty() && !allow_empty {
            self.global_search_convs.clear();
            self.global_search_hits.clear();
            self.global_search_loading = false;
            self.global_search_req_id = self.global_search_req_id.wrapping_add(1);
            return;
        }
        self.global_search_req_id = self.global_search_req_id.wrapping_add(1);
        self.global_search_loading = true;
        let _ = self.worker.tx.send(UiCommand::SearchGlobal {
            req_id: self.global_search_req_id,
            query: q,
            scope: self.global_search_scope,
        });
    }

    fn request_conv_media(&mut self, conv: &Conversation, kind: ConvMediaKind, sync_server: bool) {
        let key = (conv.id.clone(), kind);
        if self.conv_media_loading.contains(&key) {
            return;
        }
        if !sync_server && self.conv_media_cache.contains_key(&key) {
            return;
        }
        self.conv_media_loading.insert(key);
        let _ = self.worker.tx.send(UiCommand::LoadConversationMedia {
            conv_id: conv.id.clone(),
            peer_id: conv.peer_id.clone(),
            is_group: conv.is_group,
            kind,
            fetch_remote: sync_server,
        });
    }

    fn request_group_members(&mut self, conv: &Conversation, force: bool) {
        if !conv.is_group || self.group_members_loading.contains(&conv.id) {
            return;
        }
        if !force && self.group_members_cache.contains_key(&conv.id) {
            return;
        }
        self.group_members_error.remove(&conv.id);
        self.group_members_loading.insert(conv.id.clone());
        let _ = self.worker.tx.send(UiCommand::LoadGroupMembers {
            conv_id: conv.id.clone(),
            peer_id: conv.peer_id.clone(),
        });
    }

    fn load_active_info_tab(&mut self, conv: &Conversation, sync_server: bool) {
        if !conv.is_group && self.info_tab == ConvInfoTab::Members {
            self.info_tab = ConvInfoTab::PhotoVideo;
        }
        if sync_server && self.info_tab == ConvInfoTab::PhotoVideo {
            let urls_to_clear: Vec<String> = self
                .conv_media_cache
                .get(&(conv.id.clone(), ConvMediaKind::PhotoVideo))
                .map(|cached| {
                    cached
                        .iter()
                        .flat_map(|it| [it.thumb_url.trim().to_string(), it.file_url.trim().to_string()])
                        .filter(|u| !u.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            for u in urls_to_clear {
                self.clear_failed_image(&u);
                self.requested_images.remove(&format!("m:{u}"));
            }
        }
        match self.info_tab {
            ConvInfoTab::PhotoVideo => {
                self.request_conv_media(conv, ConvMediaKind::PhotoVideo, sync_server);
            }
            ConvInfoTab::File => {
                self.request_conv_media(conv, ConvMediaKind::File, sync_server);
            }
            ConvInfoTab::Link => {
                self.request_conv_media(conv, ConvMediaKind::Link, sync_server);
            }
            ConvInfoTab::Location => {
                self.request_conv_media(conv, ConvMediaKind::Location, sync_server);
            }
            ConvInfoTab::Members => {
                self.request_group_members(conv, sync_server);
            }
        }
    }

    fn jump_to_message(&mut self, conv_id: String, msg_id: String, timestamp_ms: i64) {
        if self.selected_conv_id.as_deref() != Some(conv_id.as_str()) {
            self.switch_conversation(conv_id.clone());
        }
        self.load_around_req_id = self.load_around_req_id.wrapping_add(1);
        let req_id = self.load_around_req_id;
        self.jump_pending_load = true;
        self.jump_target_msg_id = Some(msg_id.clone());
        self.highlighted_msg = Some((msg_id.clone(), Instant::now()));
        self.scroll_to_bottom_once = false;
        let _ = self.worker.tx.send(UiCommand::LoadMessagesAround {
            req_id,
            conv_id,
            target_msg_id: msg_id,
            target_ts: timestamp_ms,
        });
    }

    fn open_map_viewer(&mut self, coords: MapCoords) {
        self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
        self.map_modal = Some(MapModalState {
            center_lat: coords.lat,
            center_lon: coords.lon,
            zoom: 15,
            marker_lat: coords.lat,
            marker_lon: coords.lon,
            label: coords.label,
            pick_mode: false,
            target_conv_id: None,
            target_peer_id: None,
            target_is_group: false,
            search_query: String::new(),
            coord_input: format!("{:.6}, {:.6}", coords.lat, coords.lon),
            place_results: Vec::new(),
            searching: false,
            error: None,
            wheel_accum: 0.0,
            last_wheel_zoom: None,
        });
    }

    fn open_map_picker(&mut self, conv: &Conversation) {
        self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
        let default_lat = 10.7769_f64;
        let default_lon = 106.7009_f64;
        self.map_modal = Some(MapModalState {
            center_lat: default_lat,
            center_lon: default_lon,
            zoom: 14,
            marker_lat: default_lat,
            marker_lon: default_lon,
            label: "TP. Hồ Chí Minh".to_string(),
            pick_mode: true,
            target_conv_id: Some(conv.id.clone()),
            target_peer_id: Some(conv.peer_id.clone()),
            target_is_group: conv.is_group,
            search_query: String::new(),
            coord_input: format!("{default_lat:.6}, {default_lon:.6}"),
            place_results: Vec::new(),
            searching: false,
            error: None,
            wheel_accum: 0.0,
            last_wheel_zoom: None,
        });
    }

    fn submit_draft(&mut self, ctx: &egui::Context) {
        let Some(conv_id) = self.selected_conv_id.clone() else {
            return;
        };
        let Some(conv) = self.conversations.iter().find(|c| c.id == conv_id).cloned() else {
            return;
        };

        if let Some(staged) = self.staged_photo.take() {
            let caption = self.draft_text.trim().to_string();
            self.draft_text.clear();
            self.drafts_by_conv.remove(&conv.id);
            self.reply_target = None;
            self.upload_status = Some((conv.id.clone(), "Đang nén ảnh dán...".to_string()));
            let worker_tx = self.worker.tx.clone();
            let picker_tx = self.picker_tx.clone();
            let ctx_clone = ctx.clone();
            std::thread::spawn(move || {
                let encoded =
                    image::RgbaImage::from_raw(staged.width, staged.height, staged.rgba_bytes)
                        .ok_or_else(|| "Dữ liệu ảnh clipboard không hợp lệ.".to_string())
                        .and_then(|rgba_img| {
                            let mut cursor = std::io::Cursor::new(Vec::new());
                            image::DynamicImage::ImageRgba8(rgba_img)
                                .write_to(&mut cursor, image::ImageFormat::Png)
                                .map(|()| cursor.into_inner())
                                .map_err(|e| format!("Nén PNG ảnh dán thất bại: {e}"))
                        });
                match encoded {
                    Ok(bytes) => {
                        let _ = worker_tx.send(UiCommand::SendPhotoBytes {
                            conv_id: conv.id,
                            peer_id: conv.peer_id,
                            is_group: conv.is_group,
                            filename: staged.filename,
                            bytes,
                            width: staged.width,
                            height: staged.height,
                            caption,
                        });
                    }
                    Err(e) => {
                        let _ = picker_tx.send(PickerResult::Error(e));
                        ctx_clone.request_repaint();
                    }
                }
            });
            return;
        }

        let text = self.draft_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(target) = self.reply_target.take() {
            let _ = self.worker.tx.send(UiCommand::SendQuote {
                conv_id: conv.id.clone(),
                peer_id: conv.peer_id,
                is_group: conv.is_group,
                text,
                target: Box::new(target),
            });
        } else {
            let _ = self.worker.tx.send(UiCommand::SendMessage {
                conv_id: conv.id.clone(),
                peer_id: conv.peer_id,
                is_group: conv.is_group,
                text,
            });
        }
        self.draft_text.clear();
        self.drafts_by_conv.remove(&conv.id);
    }

    fn try_stage_clipboard_image(
        &mut self,
        ctx: &egui::Context,
        allow_when_text_present: bool,
    ) -> bool {
        let Ok(mut cb) = arboard::Clipboard::new() else {
            return false;
        };
        if !allow_when_text_present {
            if let Ok(text) = cb.get_text() {
                if !text.trim().is_empty() {
                    return false;
                }
            }
        }
        let Ok(img_data) = cb.get_image() else {
            return false;
        };
        let w = img_data.width as u32;
        let h = img_data.height as u32;
        if w == 0 || h == 0 {
            return false;
        }
        let raw_rgba = img_data.bytes.into_owned();
        let Some(rgba_img) = image::RgbaImage::from_raw(w, h, raw_rgba.clone()) else {
            return false;
        };
        let (pw, ph, preview_rgba) =
            resize_media_rgba(image::DynamicImage::ImageRgba8(rgba_img), 180);
        let color_img = ColorImage::from_rgba_unmultiplied([pw, ph], &preview_rgba);
        let tex = ctx.load_texture("staged-clip", color_img, TextureOptions::LINEAR);
        self.staged_photo = Some(StagedPhoto {
            filename: "clipboard.png".to_string(),
            rgba_bytes: raw_rgba,
            width: w,
            height: h,
            preview_tex: tex,
        });
        true
    }

    fn trigger_photo_picker(&self, ctx: &egui::Context, conv: &Conversation) {
        if self
            .open_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.open_dialog_in_flight);
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        let cid = conv.id.clone();
        let pid = conv.peer_id.clone();
        let is_group = conv.is_group;
        std::thread::spawn(move || {
            let _guard = AtomicFlagGuard(guard_flag);
            if let Some(path) = pick_photo_file() {
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.len() > 25 * 1024 * 1024 => {
                        let _ = tx.send(PickerResult::Error(
                            "Ảnh vượt giới hạn 25 MB.".to_string(),
                        ));
                        ctx_clone.request_repaint();
                        return;
                    }
                    Err(e) => {
                        let _ = tx.send(PickerResult::Error(format!(
                            "Không đọc được thông tin ảnh: {e}"
                        )));
                        ctx_clone.request_repaint();
                        return;
                    }
                    Ok(_) => {}
                }
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let (w, h) = image::load_from_memory(&bytes)
                            .map(|img| (img.width(), img.height()))
                            .unwrap_or((800, 600));
                        let filename = path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_else(|| "photo.png".to_string());
                        let _ = tx.send(PickerResult::Photo {
                            conv_id: cid,
                            peer_id: pid,
                            is_group,
                            filename,
                            bytes,
                            width: w,
                            height: h,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(PickerResult::Error(format!(
                            "Không đọc được file ảnh: {e}"
                        )));
                    }
                }
                ctx_clone.request_repaint();
            }
        });
    }

    fn trigger_file_picker(&self, ctx: &egui::Context, conv: &Conversation) {
        if self
            .open_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.open_dialog_in_flight);
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        let cid = conv.id.clone();
        let pid = conv.peer_id.clone();
        let is_group = conv.is_group;
        std::thread::spawn(move || {
            let _guard = AtomicFlagGuard(guard_flag);
            if let Some(path) = pick_any_file() {
                let _ = tx.send(PickerResult::File {
                    conv_id: cid,
                    peer_id: pid,
                    is_group,
                    path,
                });
                ctx_clone.request_repaint();
            }
        });
    }

    fn render_login_screen(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();

        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.chat_bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let screen_r = ui.max_rect();
                if t.has_gradients {
                    paint_linear_gradient(
                        ui.painter(),
                        screen_r,
                        &t.chat_bg_stops(),
                        GradientAxis::Diagonal,
                    );
                }
                if t.has_prism_accents {
                    let top_bar =
                        Rect::from_min_size(screen_r.min, Vec2::new(screen_r.width(), 2.5));
                    paint_prism_hairline(ui.painter(), top_bar);
                }

                Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin::symmetric(18, 12))
                    .show(ui, |ui| {
                        let top_row_w = ui.available_width().max(160.0);
                        let ram_private_mb = self.ram.private_mb;
                        let ram_working_set_mb = self.ram.working_set_mb;
                        let paint_ram_pill = |ui: &mut egui::Ui| {
                            let ram_bg = Color32::from_rgba_unmultiplied(
                                t.online_dot.r(),
                                t.online_dot.g(),
                                t.online_dot.b(),
                                22,
                            );
                            let ram_border = Color32::from_rgba_unmultiplied(
                                t.online_dot.r(),
                                t.online_dot.g(),
                                t.online_dot.b(),
                                72,
                            );
                            Frame::new()
                                .fill(ram_bg)
                                .stroke(Stroke::new(1.0_f32, ram_border))
                                .corner_radius(CornerRadius::same(12))
                                .inner_margin(Margin::symmetric(10, 4))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "● RAM: {:.1} MB Private  |  {:.1} MB WS",
                                            ram_private_mb, ram_working_set_mb
                                        ))
                                        .size(11.5)
                                        .strong()
                                        .color(t.online_dot),
                                    );
                                });
                        };
                        let mut paint_top_actions = |ui: &mut egui::Ui, rtl: bool| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                            let mut add_btns = |ui: &mut egui::Ui| {
                                if paint_pill_button(
                                    ui,
                                    "🔑 PIN",
                                    self.show_pin_modal || self.pin_state.enabled,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Cài đặt khóa mã PIN 5 số & tự động khóa")
                                .clicked()
                                {
                                    self.open_pin_settings_modal();
                                }
                                if paint_pill_button(
                                    ui,
                                    "✨ AI",
                                    self.show_ai_modal || self.ai_addon_available,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Cài đặt gói Trợ lý AI OpenAI tùy chọn")
                                .clicked()
                                {
                                    self.ai_draft_settings = self.ai_settings.clone();
                                    self.show_ai_modal = !self.show_ai_modal;
                                }
                                if paint_pill_button(
                                    ui,
                                    &format!("Style: {}", self.theme.display_name()),
                                    self.show_theme_modal,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Đổi giao diện (Ctrl+Shift+T để chuyển nhanh)")
                                .clicked()
                                {
                                    self.show_theme_modal = !self.show_theme_modal;
                                }
                                let upd_label = if let Some(rel) = &self.update_release {
                                    format!("Cập nhật v{}", rel.version)
                                } else {
                                    "Cập nhật".to_string()
                                };
                                if paint_pill_button(
                                    ui,
                                    &upd_label,
                                    self.show_update_modal || self.update_release.is_some(),
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text(format!(
                                    "Kiểm tra cập nhật & xem log thay đổi (LVZ v{CURRENT_VERSION})"
                                ))
                                .clicked()
                                {
                                    self.show_update_modal = !self.show_update_modal;
                                    if self.show_update_modal {
                                        self.trigger_update_check_if_needed();
                                    }
                                }
                                if paint_pill_button(
                                    ui,
                                    if self.show_logs { "Ẩn Log" } else { "Xem Log" },
                                    self.show_logs,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .clicked()
                                {
                                    self.show_logs = !self.show_logs;
                                }
                                if paint_pill_button(
                                    ui,
                                    "+ Thêm TK",
                                    self.show_accounts_modal,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Mở thêm cửa sổ LVZ cho tài khoản Zalo khác")
                                .clicked()
                                {
                                    self.show_accounts_modal = !self.show_accounts_modal;
                                    self.account_launch_error = None;
                                    if self.show_accounts_modal {
                                        self.refresh_accounts_modal_cache();
                                    }
                                }
                            };
                            if rtl {
                                add_btns(ui);
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    add_btns(ui);
                                });
                            }
                        };
                        if top_row_w >= 620.0 {
                            ui.allocate_ui_with_layout(
                                Vec2::new(top_row_w, 0.0),
                                Layout::right_to_left(Align::TOP),
                                |ui| {
                                    paint_top_actions(ui, true);
                                    let left_w = ui.available_width().max(120.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(left_w, 0.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            paint_ram_pill(ui);
                                        },
                                    );
                                },
                            );
                        } else {
                            paint_ram_pill(ui);
                            ui.add_space(6.0);
                            paint_top_actions(ui, false);
                        }
                    });

                ScrollArea::vertical()
                    .id_salt("login-hero-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.vertical_centered(|ui| {
                    let hero_cr = CornerRadius::same(18);
                    let hero_slot = ui.painter().add(Shape::Noop);
                    let hero_resp = Frame::new()
                        .fill(Color32::TRANSPARENT)
                        .corner_radius(hero_cr)
                        .inner_margin(Margin::symmetric(28, 24))
                        .show(ui, |ui| {
                            ui.set_width(300.0);
                            ui.vertical_centered(|ui| {
                                self.render_lvz_pixel_logo(ctx, ui, 76.0);
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("LVZ")
                                        .size(30.0)
                                        .strong()
                                        .color(t.accent),
                                );
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new("Đăng nhập Zalo Native bằng mã QR")
                                        .size(13.5)
                                        .strong()
                                        .color(t.text_primary),
                                );
                                ui.label(
                                    RichText::new("LVZ Rust GPU Core — Không Chromium")
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                                ui.add_space(16.0);

                                match &self.auth_phase {
                                    AuthPhase::Initializing | AuthPhase::RequestingQr => {
                                        ui.add_space(64.0);
                                        ui.spinner();
                                        ui.add_space(12.0);
                                        ui.label(
                                            RichText::new("Đang lấy mã QR từ Zalo...")
                                                .size(13.5)
                                                .color(t.text_primary),
                                        );
                                        ui.add_space(64.0);
                                    }
                                    AuthPhase::WaitingScan => {
                                        if let Some(tex) = &self.qr_texture {
                                            Frame::new()
                                                .fill(Color32::WHITE)
                                                .stroke(Stroke::new(1.0_f32, t.border))
                                                .corner_radius(CornerRadius::same(12))
                                                .inner_margin(Margin::same(12))
                                                .show(ui, |ui| {
                                                    ui.image((tex.id(), Vec2::splat(212.0)));
                                                });
                                        }
                                        ui.add_space(14.0);
                                        ui.label(
                                            RichText::new("Mở Zalo trên điện thoại và quét mã")
                                                .size(13.5)
                                                .strong()
                                                .color(t.text_primary),
                                        );
                                        ui.add_space(3.0);
                                        ui.label(
                                            RichText::new("Khuyến nghị test trước trên tài khoản phụ")
                                                .size(11.5)
                                                .color(t.text_muted),
                                        );
                                        ui.add_space(12.0);
                                        if paint_pill_button(
                                            ui,
                                            "Tải lại mã QR",
                                            false,
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            let _ = self.worker.tx.send(UiCommand::RefreshQr);
                                        }
                                    }
                                    AuthPhase::ScannedWaitingConfirm { user_name } => {
                                        ui.add_space(46.0);
                                        ui.spinner();
                                        ui.add_space(14.0);
                                        ui.label(
                                            RichText::new(format!("Đã quét bởi: {user_name}"))
                                                .size(15.5)
                                                .strong()
                                                .color(t.accent),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new("Hãy bấm Xác nhận đăng nhập trên điện thoại")
                                                .size(12.5)
                                                .color(t.text_primary),
                                        );
                                        ui.add_space(46.0);
                                    }
                                    AuthPhase::OfflineRetry(reason) => {
                                        ui.add_space(22.0);
                                        ui.label(
                                            RichText::new("Mất kết nối tạm thời với máy chủ Zalo")
                                                .size(15.0)
                                                .strong()
                                                .color(t.warn_fg),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(
                                                "Phiên đăng nhập trước của bạn vẫn được giữ nguyên (không cần quét lại mã QR).",
                                            )
                                            .size(12.0)
                                            .color(t.text_primary),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(reason).size(11.5).color(t.text_muted),
                                        );
                                        ui.add_space(16.0);
                                        if paint_gradient_cta_button(
                                            ui,
                                            "Thử kết nối lại",
                                            Vec2::new(186.0, 36.0),
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            let _ =
                                                self.worker.tx.send(UiCommand::RetrySessionLogin);
                                        }
                                        ui.add_space(8.0);
                                        if paint_pill_button(
                                            ui,
                                            "Quét mã QR mới",
                                            false,
                                            CornerRadius::same(10),
                                            &t,
                                        )
                                        .on_hover_text(
                                            "Chỉ dùng khi muốn bỏ phiên hiện tại và đăng nhập bằng QR mới",
                                        )
                                        .clicked()
                                        {
                                            let _ = self.worker.tx.send(UiCommand::RefreshQr);
                                        }
                                        ui.add_space(22.0);
                                    }
                                    AuthPhase::Expired(reason) | AuthPhase::Error(reason) => {
                                        ui.add_space(30.0);
                                        ui.label(
                                            RichText::new("Không thể đăng nhập bằng QR")
                                                .size(15.0)
                                                .strong()
                                                .color(t.error_fg),
                                        );
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new(reason).size(12.0).color(t.text_muted),
                                        );
                                        ui.add_space(16.0);
                                        if paint_gradient_cta_button(
                                            ui,
                                            "Tạo mã QR mới",
                                            Vec2::new(186.0, 36.0),
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            let _ = self.worker.tx.send(UiCommand::RefreshQr);
                                        }
                                        ui.add_space(30.0);
                                    }
                                    AuthPhase::Authenticated => {
                                        ui.spinner();
                                        ui.label("Đang đồng bộ hội thoại...");
                                    }
                                }
                            });
                        });

                    let hero_r = hero_resp.response.rect;
                    paint_elevated_card_bg(
                        ui.painter(),
                        hero_slot,
                        hero_r,
                        hero_cr,
                        t.card_bg,
                        Stroke::new(1.0_f32, t.border),
                        Some((t.shadow_color, 24, [0, 8])),
                    );
                    let accent_bar = Rect::from_min_size(hero_r.min, Vec2::new(hero_r.width(), 4.0));
                    let bar_cr = CornerRadius {
                        nw: 18,
                        ne: 18,
                        sw: 0,
                        se: 0,
                    };
                    if t.has_gradients {
                        paint_rounded_gradient(
                            ui.painter(),
                            accent_bar,
                            bar_cr,
                            &t.accent_stops(),
                            GradientAxis::Horizontal,
                            None,
                        );
                    } else {
                        ui.painter().rect_filled(accent_bar, bar_cr, t.accent);
                    }

                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!("Protocol target: {ZALO_BUILD_PROVENANCE}"))
                            .size(11.5)
                            .color(t.text_muted),
                    );
                });
                    });
            });

        if self.show_logs {
            self.render_log_drawer(ctx);
        }
    }

    fn render_lvz_pixel_logo(
        &self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        size: f32,
    ) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
        if !self.lvz_logo_frames.is_empty() {
            let should_animate = self.auth_phase != AuthPhase::Authenticated
                || self.mobile_sync_active
                || matches!(self.ws_status, WsStatus::Connecting)
                || resp.hovered();
            let frame_idx = if should_animate {
                ((self.anim_start.elapsed().as_millis() / 180) as usize)
                    % self.lvz_logo_frames.len()
            } else {
                0
            };
            let tex = &self.lvz_logo_frames[frame_idx];
            ui.painter().image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            if should_animate && ctx.input(|i| i.focused) {
                ctx.request_repaint_after(Duration::from_millis(240));
            }
        }
        resp
    }

    fn render_avatar(
        &self,
        ui: &mut egui::Ui,
        avatar_url: &str,
        fallback_name: &str,
        is_group: bool,
        diameter: f32,
        ring_accent: bool,
    ) -> egui::Response {
        let t = self.theme.spec();
        render_avatar_with_cache(
            ui,
            &self.avatar_textures,
            avatar_url,
            fallback_name,
            is_group,
            diameter,
            if ring_accent {
                Some((t.accent, t.rail_icon_active_bg, t.rail_icon_active_fg))
            } else {
                None
            },
        )
    }

    fn render_nav_rail(&mut self, ctx: &egui::Context, t: ThemeSpec) -> (Rect, Rect, Rect) {
        let mut top_rect = Rect::NOTHING;
        let mut bottom_rect = Rect::NOTHING;
        let panel_resp = egui::SidePanel::left("zalo-nav-rail")
            .exact_width(64.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(t.rail_bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let rail_rect = ui.max_rect();
                if t.has_gradients {
                    paint_linear_gradient(
                        ui.painter(),
                        rail_rect,
                        &t.rail_stops(),
                        GradientAxis::Vertical,
                    );
                }
                ui.painter().line_segment(
                    [
                        Pos2::new(rail_rect.right() - 0.5, rail_rect.top()),
                        Pos2::new(rail_rect.right() - 0.5, rail_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, t.border),
                );
                if t.has_prism_accents {
                    let top_strip =
                        Rect::from_min_size(rail_rect.min, Vec2::new(rail_rect.width(), 2.5));
                    paint_prism_hairline(ui.painter(), top_strip);
                }
                ui.spacing_mut().scroll = egui::style::ScrollStyle::floating();
                Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin::symmetric(8, 10))
                    .show(ui, |ui| {
                        let rail_inner_h = ui.available_height();
                        ScrollArea::vertical()
                            .id_salt("zalo-nav-rail-scroll")
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                            )
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.vertical_centered(|ui| {
                                    let top_resp = ui.vertical_centered(|ui| {
                                        self.render_lvz_pixel_logo(ctx, ui, 40.0)
                                            .on_hover_text("LVZ — Zalo Native Core");
                                        ui.add_space(2.0);
                                        ui.label(
                                            RichText::new("LVZ")
                                                .size(10.0)
                                                .strong()
                                                .color(t.rail_icon_fg),
                                        );
                                        ui.add_space(10.0);

                                        let resp = self.render_avatar(
                                            ui,
                                            &self.self_avatar_url,
                                            &self.logged_name,
                                            false,
                                            42.0,
                                            true,
                                        );
                                        resp.on_hover_text(format!(
                                            "{} (UID: {})",
                                            self.logged_name, self.logged_uid
                                        ));

                                        ui.add_space(14.0);

                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Search,
                                            "Tìm kiếm toàn bộ & tra SĐT (Ctrl+K)",
                                            self.show_global_search,
                                            &t,
                                        ) {
                                            if self.show_global_search {
                                                self.close_global_search();
                                            } else {
                                                self.open_global_search();
                                            }
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Chat,
                                            "Tất cả tin nhắn",
                                            self.conv_filter == ConvFilter::All,
                                            &t,
                                        ) {
                                            self.conv_filter = ConvFilter::All;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Friends,
                                            "Danh sách bạn bè",
                                            self.conv_filter == ConvFilter::Friends,
                                            &t,
                                        ) {
                                            self.conv_filter = ConvFilter::Friends;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Groups,
                                            "Danh sách nhóm",
                                            self.conv_filter == ConvFilter::Groups,
                                            &t,
                                        ) {
                                            self.conv_filter = ConvFilter::Groups;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::AddAccount,
                                            "Nhiều tài khoản (Mở thêm cửa sổ Zalo)",
                                            self.show_accounts_modal,
                                            &t,
                                        ) {
                                            self.show_accounts_modal = !self.show_accounts_modal;
                                            self.account_launch_error = None;
                                            if self.show_accounts_modal {
                                                self.refresh_accounts_modal_cache();
                                            }
                                        }
                                    });
                                    top_rect = top_resp.response.rect;

                                    let bottom_est_h = 6.0 * 42.0 + 5.0 * 8.0;
                                    let gap =
                                        (rail_inner_h - top_rect.height() - bottom_est_h).max(12.0);
                                    ui.add_space(gap);

                                    let update_tooltip = if let Some(rel) = &self.update_release {
                                        format!(
                                            "Cập nhật LVZ: Có bản v{} mới! (Hiện tại v{CURRENT_VERSION})",
                                            rel.version
                                        )
                                    } else if matches!(self.update_state, UpdateUiState::Checking) {
                                        "Đang kiểm tra cập nhật LVZ trên GitHub...".to_string()
                                    } else {
                                        format!("Kiểm tra cập nhật LVZ (Hiện tại v{CURRENT_VERSION})")
                                    };
                                    let has_update_badge = self.update_release.is_some();

                                    let bot_resp = ui.vertical_centered(|ui| {
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Sync,
                                            "Đồng bộ hồ sơ, Cloud, ghim & tin nhắn gần đây",
                                            false,
                                            &t,
                                        ) {
                                            let _ =
                                                self.worker.tx.send(UiCommand::RefreshConversations);
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Update {
                                                has_update: has_update_badge,
                                            },
                                            &update_tooltip,
                                            self.show_update_modal,
                                            &t,
                                        ) {
                                            self.show_update_modal = !self.show_update_modal;
                                            if self.show_update_modal {
                                                self.trigger_update_check_if_needed();
                                            }
                                        }
                                        ui.add_space(8.0);
                                        let muted_cnt =
                                            self.notification_settings.muted_conv_ids.len();
                                        let notify_tip = if !self.notification_settings.enabled {
                                            "Thông báo Windows: ĐANG TẮT (bấm để bật/tắt từng thông báo)".to_string()
                                        } else if muted_cnt > 0 {
                                            format!("Thông báo Windows: ĐANG BẬT ({muted_cnt} hội thoại tắt) — bấm để cài đặt")
                                        } else {
                                            "Thông báo Windows: ĐANG BẬT — bấm để bật/tắt từng thông báo".to_string()
                                        };
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Bell(self.notification_settings.enabled),
                                            &notify_tip,
                                            self.show_notification_modal
                                                || self.notification_settings.enabled,
                                            &t,
                                        ) {
                                            self.show_notification_modal =
                                                !self.show_notification_modal;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Theme,
                                            &format!(
                                                "Giao diện: {} (Ctrl+Shift+T để đổi nhanh)",
                                                self.theme.display_name()
                                            ),
                                            self.show_theme_modal,
                                            &t,
                                        ) {
                                            self.show_theme_modal = !self.show_theme_modal;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Log,
                                            if self.show_logs {
                                                "Ẩn Log kết nối"
                                            } else {
                                                "Xem Log kết nối"
                                            },
                                            self.show_logs,
                                            &t,
                                        ) {
                                            self.show_logs = !self.show_logs;
                                        }
                                        ui.add_space(8.0);
                                        if paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Logout,
                                            "Đăng xuất",
                                            false,
                                            &t,
                                        ) {
                                            let _ = self.worker.tx.send(UiCommand::Logout);
                                        }
                                    });
                                    bottom_rect = bot_resp.response.rect;
                                });
                            });
                    });
            });
        (panel_resp.response.rect, top_rect, bottom_rect)
    }

    fn render_main_chat(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();

        if !self.self_avatar_url.is_empty() {
            let avt = self.self_avatar_url.clone();
            self.request_image_once(&avt, true);
        }

        // 1. Left Navigation Rail
        let _ = self.render_nav_rail(ctx, t);

        let ai_card = AiSidebarCardState {
            visible: self.ai_addon_available || !self.ai_settings.prompt_dismissed,
            addon_installed: self.ai_addon_available,
            enabled: self.ai_settings.enabled,
            busy: self.ai_active_req_id.is_some(),
            model_label: self.ai_settings.model.clone(),
        };

        // 2. Middle Conversation List Pane
        let ConvListRenderOutput {
            panel_rect: _,
            to_fetch_avatars,
            clicked_conv,
            open_global_search,
            open_ai_settings,
            toggle_pin,
            toggle_unread,
            toggle_mute,
            open_info,
        } = render_conv_list_side_panel_with_ai(
            ctx,
            &mut self.search_query,
            &mut self.conv_filter,
            &self.conversations,
            self.selected_conv_id.as_deref(),
            &self.avatar_textures,
            &self.failed_images,
            &self.notification_settings.muted_conv_ids,
            self.lightbox.is_none(),
            Some(&ai_card),
            t,
        );

        for u in to_fetch_avatars {
            self.request_image_once(&u, true);
        }
        if open_global_search {
            self.open_global_search();
        }
        if open_ai_settings {
            self.ai_draft_settings = self.ai_settings.clone();
            self.show_ai_modal = true;
        }
        if let Some((cid, pinned)) = toggle_pin {
            if let Some(conv) = self.conversations.iter().find(|c| c.id == cid).cloned() {
                let _ = self.worker.tx.send(UiCommand::TogglePinConversation {
                    conv_id: conv.id,
                    peer_id: conv.peer_id,
                    is_group: conv.is_group,
                    pin: pinned,
                });
            }
        }
        if let Some((cid, unread)) = toggle_unread {
            if let Some(conv) = self.conversations.iter().find(|c| c.id == cid).cloned() {
                let _ = self.worker.tx.send(UiCommand::ToggleMarkUnread {
                    conv_id: conv.id,
                    peer_id: conv.peer_id,
                    is_group: conv.is_group,
                    mark_unread: unread,
                });
            }
        }
        if let Some(cid) = toggle_mute {
            self.notification_settings.toggle_conv_muted(&cid);
            self.save_notification_settings();
        }
        if let Some(cid) = open_info {
            if self.selected_conv_id.as_deref() != Some(cid.as_str()) {
                self.select_conversation(cid.clone());
            }
            self.show_info_panel = true;
            if let Some(conv) = self.conversations.iter().find(|c| c.id == cid).cloned() {
                self.load_active_info_tab(&conv, false);
            }
        }
        if let Some(cid) = clicked_conv {
            self.select_conversation(cid);
        }

        // 3. Log drawer if toggled
        if self.show_logs {
            self.render_log_drawer(ctx);
        }

        // 3.5 Right Conversation Info / Media Drawer (must precede CentralPanel)
        if self.show_info_panel {
            self.render_conv_info_panel(ctx, t);
        }

        // 4. Right Active Chat Pane
        let mut to_fetch_media: Vec<String> = Vec::new();
        let mut retry_media_items: Vec<(String, String, bool)> = Vec::new();
        let mut pending_reply: Option<ChatMessage> = None;
        let mut pending_reaction: Option<(ChatMessage, &'static str, i32)> = None;
        let mut pending_undo: Option<ChatMessage> = None;
        let mut pending_forward: Option<ChatMessage> = None;
        let mut pending_delete: Option<ChatMessage> = None;
        let mut pending_ai_file: Option<(ChatMessage, AiFileAction)> = None;
        let mut pending_ai_prompt: Option<ChatMessage> = None;
        let mut open_map_target: Option<MapCoords> = None;
        let mut pending_callback: Option<bool> = None;

        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.chat_bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                // Multi-stop atmospheric pastel backdrop across entire chat pane (behind frosted header & composer)
                let canvas_rect = ui.max_rect();
                if t.has_gradients {
                    paint_linear_gradient(
                        ui.painter(),
                        canvas_rect,
                        &t.chat_bg_stops(),
                        GradientAxis::Diagonal,
                    );
                }

                let is_ai_selected = self.selected_conv_id.as_deref() == Some(AI_CONV_ID);
                let selected = if is_ai_selected {
                    None
                } else {
                    self.selected_conv_id
                        .as_ref()
                        .and_then(|id| self.conversations.iter().find(|c| &c.id == id))
                        .cloned()
                };

                let can_call_selected = selected.as_ref().is_some_and(|c| {
                    !c.peer_id.is_empty()
                        && c.peer_id != self.logged_uid
                        && c.name != "Cloud của tôi"
                });
                let call_header_state = CallHeaderState {
                    can_call: can_call_selected,
                    is_group: selected.as_ref().is_some_and(|c| c.is_group),
                    available: self.call_available,
                    in_call: self.in_call,
                };
                let ai_header_state = AiHeaderState {
                    is_ai_conv: is_ai_selected,
                    show_header_ai_btn: true,
                    addon_installed: self.ai_addon_available,
                    enabled: self.ai_settings.enabled,
                };

                // Header bar
                let header_actions = render_chat_header_bar_ex(
                    ui,
                    selected.as_ref(),
                    &self.avatar_textures,
                    self.ram.private_mb,
                    &self.ws_status,
                    &self.sync_status,
                    self.show_chat_search,
                    self.show_info_panel,
                    call_header_state,
                    Some(ai_header_state),
                    self.pin_state.enabled,
                    t,
                );
                if header_actions.open_pin_settings {
                    self.open_pin_settings_modal();
                }
                if header_actions.lock_now && self.pin_state.enabled {
                    self.clear_transient_state_for_lock(ctx);
                    self.pin_auto_lock_sent = true;
                    let _ = self.worker.tx.send(UiCommand::LockNow);
                }
                if header_actions.open_ai_workspace {
                    self.select_conversation(AI_CONV_ID.to_string());
                }
                if header_actions.open_ai_settings {
                    self.ai_draft_settings = self.ai_settings.clone();
                    self.show_ai_modal = true;
                }
                if header_actions.ai_summarize_conv {
                    if let Some(conv) = selected.as_ref() {
                        self.trigger_zalo_conv_ai(conv, AiChatMode::SummarizeChat, "Tiếng Việt");
                    }
                }
                if header_actions.ai_translate_conv_vi {
                    if let Some(conv) = selected.as_ref() {
                        self.trigger_zalo_conv_ai(conv, AiChatMode::TranslateChat, "Tiếng Việt");
                    }
                }
                if header_actions.ai_translate_conv_en {
                    if let Some(conv) = selected.as_ref() {
                        self.trigger_zalo_conv_ai(conv, AiChatMode::TranslateChat, "English");
                    }
                }
                if header_actions.mobile_sync {
                    let _ = self.worker.tx.send(UiCommand::SyncFromMobile);
                }
                if header_actions.full_resync {
                    let _ = self.worker.tx.send(UiCommand::FullResync);
                }
                if header_actions.refresh {
                    let _ = self.worker.tx.send(UiCommand::RefreshConversations);
                }
                if header_actions.test_notify {
                    if let Some(notifier) = &mut self.notifier {
                        notifier.notify_with_options(
                            "LVZ — Thông báo",
                            "Thông báo Windows đang hoạt động bình thường!",
                            self.notification_settings.play_sound,
                            self.notification_settings.flash_taskbar,
                        );
                    }
                }
                if header_actions.toggle_search {
                    if self.show_chat_search {
                        self.close_chat_search();
                    } else {
                        self.open_chat_search();
                    }
                }
                if header_actions.toggle_info {
                    self.show_info_panel = !self.show_info_panel;
                    if self.show_info_panel {
                        if let Some(conv) = selected.as_ref() {
                            self.load_active_info_tab(conv, false);
                        }
                    }
                }
                if header_actions.start_audio_call {
                    if let Some(conv) = selected.as_ref() {
                        self.trigger_call_for_conv(conv, false);
                    }
                }
                if header_actions.start_video_call {
                    if let Some(conv) = selected.as_ref() {
                        self.trigger_call_for_conv(conv, true);
                    }
                }

                if self.in_call {
                    let call_label = if self.call_status_text.trim().is_empty() {
                        "Đang trong cuộc gọi Zalo..."
                    } else {
                        self.call_status_text.as_str()
                    };
                    let (end_call_clicked, _, _) = render_active_call_banner(ui, call_label, &t);
                    if end_call_clicked {
                        let _ = self.worker.tx.send(UiCommand::EndCall);
                    }
                }

                if !self.mobile_sync_banner.is_empty() {
                    let (cancel_mobile, dismiss_banner, _, _) = render_mobile_sync_banner(
                        ui,
                        self.mobile_sync_active,
                        &self.mobile_sync_banner,
                        &t,
                    );
                    if cancel_mobile {
                        let _ = self.worker.tx.send(UiCommand::CancelMobileSync);
                    }
                    if dismiss_banner {
                        self.mobile_sync_banner.clear();
                    }
                }

                if let Some(rel) = self
                    .update_release
                    .as_ref()
                    .filter(|_| !self.update_banner_dismissed)
                {
                    let (open_upd, dismiss_upd, _, _) = render_update_available_banner(
                        ui,
                        rel,
                        &self.update_state,
                        &t,
                    );
                    if open_upd {
                        self.show_update_modal = true;
                    }
                    if dismiss_upd {
                        self.update_banner_dismissed = true;
                    }
                }

                if is_ai_selected {
                    self.render_ai_workspace_pane(ctx, ui, t);
                    return;
                }

                let Some(conv) = selected else {
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.22).max(24.0));
                        let cr = CornerRadius::same(18);
                        let slot = ui.painter().add(Shape::Noop);
                        let card_resp = Frame::new()
                            .fill(Color32::TRANSPARENT)
                            .corner_radius(cr)
                            .inner_margin(Margin::symmetric(32, 28))
                            .show(ui, |ui| {
                                ui.set_max_width(440.0);
                                ui.vertical_centered(|ui| {
                                    self.render_lvz_pixel_logo(ctx, ui, 84.0);
                                    ui.add_space(12.0);
                                    ui.label(
                                        RichText::new("Chào mừng tới LVZ")
                                            .size(20.0)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new("Chọn bạn bè hoặc nhóm ở thanh bên trái để bắt đầu trò chuyện")
                                            .size(13.5)
                                            .color(t.text_muted),
                                    );
                                    ui.add_space(16.0);
                                    if paint_gradient_cta_button(
                                        ui,
                                        &format!("Style: {} (Đổi giao diện)", self.theme.display_name()),
                                        Vec2::new(220.0, 34.0),
                                        CornerRadius::same(12),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        self.show_theme_modal = true;
                                    }
                                });
                            });
                        paint_elevated_card_bg(
                            ui.painter(),
                            slot,
                            card_resp.response.rect,
                            cr,
                            t.card_bg,
                            Stroke::new(1.0_f32, t.border),
                            Some((t.shadow_color, 18, [0, 6])),
                        );
                    });
                    return;
                };

                if !self.any_modal_open() {
                    let dropped_paths: Vec<std::path::PathBuf> = ctx.input(|i| {
                        i.raw
                            .dropped_files
                            .iter()
                            .filter_map(|df| df.path.clone())
                            .filter(|p| p.is_file())
                            .collect()
                    });
                    if !dropped_paths.is_empty() {
                        self.send_error = None;
                        for path in dropped_paths {
                            let _ = self.worker.tx.send(UiCommand::SendFilePath {
                                conv_id: conv.id.clone(),
                                peer_id: conv.peer_id.clone(),
                                is_group: conv.is_group,
                                path,
                            });
                        }
                    }
                }

                let search_match_count = self.chat_search_hits.len();
                let search_list_h = if self.show_chat_search && search_match_count > 0 {
                    let raw_h: f32 = if self.chat_search_kind == Some(ConvMediaKind::PhotoVideo) {
                        236.0
                    } else {
                        132.0
                    };
                    raw_h.min((ui.available_height() * 0.34).max(96.0))
                } else {
                    0.0
                };
                let chars_per_line = ((ui.available_width() - 160.0) / 7.5).max(16.0);
                let est_draft_lines: usize = self
                    .draft_text
                    .split('\n')
                    .map(|l| ((l.chars().count() as f32) / chars_per_line).ceil().max(1.0) as usize)
                    .sum();
                let extra_draft_lines = est_draft_lines.saturating_sub(2).min(4) as f32;
                let narrow_pane = ui.available_width() < 460.0;
                let extra_composer_h = if self.reply_target.is_some() { 36.0 } else { 0.0 }
                    + if self.staged_photo.is_some() { 84.0 } else { 0.0 }
                    + if self.show_sticker_picker { 215.0 } else { 0.0 }
                    + if self.show_emoji_picker { 215.0 } else { 0.0 }
                    + if self.send_error.is_some() { 20.0 } else { 0.0 }
                    + if self.upload_status.as_ref().is_some_and(|(cid, _)| cid == &conv.id) { 20.0 } else { 0.0 }
                    + if narrow_pane { 30.0 } else { 0.0 }
                    + extra_draft_lines * 16.0;
                let search_bar_h = if self.show_chat_search {
                    let tab_avail = ui.available_width() - 66.0;
                    let tabs_wrap = tab_avail < 360.0;
                    let kho_wrap = self.chat_search_kind == Some(ConvMediaKind::PhotoVideo)
                        && ui.available_width() < 490.0;
                    let wrap_extra =
                        if tabs_wrap { 28.0 } else { 0.0 } + if kho_wrap { 28.0 } else { 0.0 };
                    82.0 + wrap_extra + search_list_h
                } else {
                    0.0
                };
                let hist_banner_h = if self.viewing_history_window_conv.as_deref() == Some(conv.id.as_str()) {
                    54.0
                } else {
                    0.0
                };
                let composer_height = 128.0 + extra_composer_h;
                let avail_h =
                    (ui.available_height() - composer_height - search_bar_h - hist_banner_h).max(100.0);

                let msgs = self
                    .messages_by_conv
                    .get(&conv.id)
                    .cloned()
                    .unwrap_or_default();
                self.ensure_unicode_fonts_for_ui(ctx, &msgs);

                if self.viewing_history_window_conv.as_deref() == Some(conv.id.as_str()) {
                    let (jump_latest, _, _) = render_history_context_banner(ui, &t);
                    if jump_latest {
                        self.viewing_history_window_conv = None;
                        self.jump_target_msg_id = None;
                        self.jump_pending_load = false;
                        self.load_around_req_id = self.load_around_req_id.wrapping_add(1);
                        self.scroll_to_bottom_once = true;
                        let _ = self.worker.tx.send(UiCommand::LoadLatestMessages {
                            conv_id: conv.id.clone(),
                        });
                    }
                }

                if self.show_chat_search {
                    let mut trigger_search_now = false;
                    let mut schedule_search_debounce = false;
                    let mut step_delta: Option<isize> = None;
                    let mut jump_hit: Option<(usize, ChatMessage)> = None;
                    let mut open_search_lightbox: Option<(String, String, String)> = None;
                    let mut open_search_url: Option<String> = None;
                    let mut open_gallery_panel = false;
                    let mut close_search = false;
                    let cur_hit_count = self.chat_search_hits.len();
                    let cur_idx = if cur_hit_count == 0 {
                        0
                    } else {
                        self.chat_search_index.min(cur_hit_count - 1)
                    };

                    Frame::new()
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(Margin::symmetric(16, 6))
                        .show(ui, |ui| {
                            let s_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 14 });
                            let s_slot = ui.painter().add(Shape::Noop);
                            let s_resp = Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .corner_radius(s_cr)
                                .inner_margin(Margin::symmetric(14, 9))
                                .show(ui, |ui| {
                                    let search_row_w = ui.available_width().max(140.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(search_row_w, 28.0),
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0;
                                            if paint_pill_button(
                                                ui,
                                                "Đóng",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                close_search = true;
                                            }
                                            ui.scope(|ui| {
                                                if self.chat_search_loading {
                                                    ui.spinner();
                                                } else if !self.chat_search_query.trim().is_empty()
                                                    || self.chat_search_kind.is_some()
                                                {
                                                    if cur_hit_count > 0 {
                                                        if paint_pill_button(
                                                            ui,
                                                            "▼",
                                                            false,
                                                            CornerRadius::same(9),
                                                            &t,
                                                        )
                                                        .on_hover_text("Kết quả mới hơn")
                                                        .clicked()
                                                        {
                                                            step_delta = Some(-1);
                                                        }
                                                        if paint_pill_button(
                                                            ui,
                                                            "▲",
                                                            false,
                                                            CornerRadius::same(9),
                                                            &t,
                                                        )
                                                        .on_hover_text("Kết quả cũ hơn")
                                                        .clicked()
                                                        {
                                                            step_delta = Some(1);
                                                        }
                                                    }
                                                    let shown_pos =
                                                        if cur_hit_count == 0 { 0 } else { cur_idx + 1 };
                                                    ui.label(
                                                        RichText::new(format!("{shown_pos}/{cur_hit_count}"))
                                                            .size(11.5)
                                                            .strong()
                                                            .color(t.accent),
                                                    );
                                                }
                                            });
                                            ui.with_layout(
                                                Layout::left_to_right(Align::Center),
                                                |ui| {
                                                    if search_row_w >= 330.0 {
                                                        ui.label(
                                                            RichText::new("Tìm lịch sử")
                                                                .size(12.0)
                                                                .strong()
                                                                .color(t.text_muted),
                                                        );
                                                    }
                                                    let pill_w = ui.available_width().max(72.0);
                                                    Frame::new()
                                                        .fill(t.input_bg)
                                                        .stroke(Stroke::new(1.0_f32, t.border))
                                                        .corner_radius(CornerRadius::same(12))
                                                        .inner_margin(Margin::symmetric(10, 4))
                                                        .show(ui, |ui| {
                                                            let search_te =
                                                                egui::TextEdit::singleline(
                                                                    &mut self.chat_search_query,
                                                                )
                                                                .id(egui::Id::new("lvz_in_chat_search_input"))
                                                                .frame(false)
                                                                .hint_text("Tìm trong hội thoại...")
                                                                .interactive(self.lightbox.is_none())
                                                                .desired_width(
                                                                    (pill_w - 22.0).max(52.0),
                                                                );
                                                            let resp = ui.add(search_te);
                                                            if self.chat_search_focus_once {
                                                                self.chat_search_focus_once = false;
                                                                resp.request_focus();
                                                            }
                                                            if (resp.has_focus() || resp.lost_focus())
                                                                && ctx.input(|i| {
                                                                    i.key_pressed(
                                                                        egui::Key::Enter,
                                                                    )
                                                                })
                                                            {
                                                                trigger_search_now = true;
                                                                resp.request_focus();
                                                            } else if resp.changed() {
                                                                if self.chat_search_query.trim().is_empty()
                                                                    && self.chat_search_kind.is_none()
                                                                {
                                                                    trigger_search_now = true;
                                                                } else {
                                                                    schedule_search_debounce = true;
                                                                }
                                                            }
                                                        });
                                                },
                                            );
                                        },
                                    );
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                        let prev_kind = self.chat_search_kind;
                                        paint_segmented_tabs(
                                            ui,
                                            &mut self.chat_search_kind,
                                            &[
                                                (None, "Tất cả"),
                                                (Some(ConvMediaKind::PhotoVideo), "Ảnh/Video"),
                                                (Some(ConvMediaKind::File), "File"),
                                                (Some(ConvMediaKind::Link), "Link"),
                                                (Some(ConvMediaKind::Location), "Vị trí"),
                                            ],
                                            false,
                                            &t,
                                        );
                                        if self.chat_search_kind != prev_kind {
                                            trigger_search_now = true;
                                        }
                                        if self.chat_search_kind == Some(ConvMediaKind::PhotoVideo)
                                            && paint_pill_button(
                                                ui,
                                                "Mở kho (Ctrl+I)",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .on_hover_text("Mở toàn bộ kho ảnh & video ở panel bên phải")
                                            .clicked()
                                        {
                                            open_gallery_panel = true;
                                        }
                                    });
                                    if !self.chat_search_hits.is_empty() {
                                        ui.add_space(6.0);
                                        if self.chat_search_kind == Some(ConvMediaKind::PhotoVideo) {
                                            ScrollArea::vertical()
                                                .id_salt(("in-chat-search-hits", &conv.id, "grid"))
                                                .max_height(224.0)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    let cols =
                                                        ((ui.available_width() + 6.0) / 112.0).floor().max(2.0) as usize;
                                                    let card_w = ((ui.available_width()
                                                        - (cols.saturating_sub(1) as f32) * 6.0)
                                                        / cols as f32)
                                                        .clamp(78.0, 140.0);
                                                    for row in self.chat_search_hits.chunks(cols) {
                                                        let base_idx = (row.as_ptr() as usize
                                                            - self.chat_search_hits.as_ptr() as usize)
                                                            / std::mem::size_of::<ChatMessage>();
                                                        ui.horizontal(|ui| {
                                                            ui.spacing_mut().item_spacing.x = 6.0;
                                                            for (offset, hit) in row.iter().enumerate() {
                                                                let idx = base_idx + offset;
                                                                let selected_hit = idx == cur_idx;
                                                                let who = if hit.is_self {
                                                                    "Bạn"
                                                                } else if !hit.sender_name.is_empty() {
                                                                    hit.sender_name.as_str()
                                                                } else {
                                                                    conv.name.as_str()
                                                                };
                                                                let ev = render_media_search_card(
                                                                    ui,
                                                                    hit,
                                                                    who,
                                                                    card_w,
                                                                    selected_hit,
                                                                    &self.media_textures,
                                                                    &self.failed_images,
                                                                    &self.failed_image_reasons,
                                                                    &t,
                                                                    &mut to_fetch_media,
                                                                );
                                                                if ev.retry_media {
                                                                    retry_media_items.push((
                                                                        hit.thumb_url.clone(),
                                                                        hit.file_url.clone(),
                                                                        is_video_msg_type(&hit.msg_type),
                                                                    ));
                                                                } else if ev.open_preview {
                                                                    self.chat_search_index = idx;
                                                                    if is_video_msg_type(&hit.msg_type) {
                                                                        let u = if !hit.file_url.trim().is_empty() {
                                                                            hit.file_url.as_str()
                                                                        } else {
                                                                            hit.thumb_url.as_str()
                                                                        };
                                                                        open_search_url = Some(u.to_string());
                                                                    } else {
                                                                        open_search_lightbox = Some((
                                                                            hit.msg_id.clone(),
                                                                            hit.thumb_url.clone(),
                                                                            hit.file_url.clone(),
                                                                        ));
                                                                    }
                                                                } else if ev.jump_msg {
                                                                    jump_hit = Some((idx, hit.clone()));
                                                                }
                                                            }
                                                        });
                                                        ui.add_space(6.0);
                                                    }
                                                });
                                        } else {
                                            ScrollArea::vertical()
                                                .id_salt(("in-chat-search-hits", &conv.id, "list"))
                                                .max_height(122.0)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    for (idx, hit) in self.chat_search_hits.iter().enumerate() {
                                                        let selected_hit = idx == cur_idx;
                                                        let who = if hit.is_self {
                                                            "Bạn"
                                                        } else if !hit.sender_name.is_empty() {
                                                            hit.sender_name.as_str()
                                                        } else {
                                                            conv.name.as_str()
                                                        };
                                                        let snippet = clamp_ui_text(
                                                            &hit.content.replace('\n', " "),
                                                            72,
                                                        );
                                                        let line = format!(
                                                            "[{}] {}: {}",
                                                            format_search_ts(hit.timestamp_ms),
                                                            who,
                                                            snippet
                                                        );
                                                        if is_visual_media_msg(hit) {
                                                            ui.horizontal(|ui| {
                                                                let (t_rect, t_resp) = ui.allocate_exact_size(
                                                                    Vec2::splat(38.0),
                                                                    Sense::click(),
                                                                );
                                                                paint_media_thumb_box(
                                                                    ui,
                                                                    t_rect,
                                                                    hit,
                                                                    selected_hit,
                                                                    &self.media_textures,
                                                                    &self.failed_images,
                                                                    &self.failed_image_reasons,
                                                                    &t,
                                                                    &mut to_fetch_media,
                                                                );
                                                                if t_resp.clicked() {
                                                                    let thumb_u = best_preview_thumb_url_in_cache(
                                                                        hit,
                                                                        &self.failed_images,
                                                                        Some(&self.media_textures),
                                                                    );
                                                                    let is_vid = is_video_msg_type(&hit.msg_type);
                                                                    let has_any_http = is_safe_http_url(&hit.thumb_url)
                                                                        || is_safe_http_url(&hit.file_url);
                                                                    if is_vid {
                                                                        let u = if !hit.file_url.trim().is_empty() {
                                                                            hit.file_url.as_str()
                                                                        } else {
                                                                            hit.thumb_url.as_str()
                                                                        };
                                                                        open_search_url = Some(u.to_string());
                                                                    } else if thumb_u.is_empty() && has_any_http {
                                                                        retry_media_items.push((
                                                                            hit.thumb_url.clone(),
                                                                            hit.file_url.clone(),
                                                                            false,
                                                                        ));
                                                                    } else {
                                                                        open_search_lightbox = Some((
                                                                            hit.msg_id.clone(),
                                                                            hit.thumb_url.clone(),
                                                                            hit.file_url.clone(),
                                                                        ));
                                                                    }
                                                                }
                                                                if ui.selectable_label(selected_hit, line).clicked() {
                                                                    jump_hit = Some((idx, hit.clone()));
                                                                }
                                                            });
                                                        } else if ui.selectable_label(selected_hit, line).clicked() {
                                                            jump_hit = Some((idx, hit.clone()));
                                                        }
                                                    }
                                                });
                                        }
                                    }
                                });
                            paint_elevated_card_bg(
                                ui.painter(),
                                s_slot,
                                s_resp.response.rect,
                                s_cr,
                                t.surface_glass,
                                Stroke::new(1.0_f32, t.border),
                                Some((t.shadow_color, 12, [0, 2])),
                            );
                        });

                    if close_search {
                        self.close_chat_search();
                    } else {
                        if let Some(u) = open_search_url {
                            self.open_external_url(&u);
                        }
                        if open_gallery_panel {
                            self.show_info_panel = true;
                            self.info_tab = ConvInfoTab::PhotoVideo;
                            self.request_conv_media(&conv, ConvMediaKind::PhotoVideo, false);
                        }
                        if let Some((mid, thumb_u, file_u)) = open_search_lightbox {
                            let items = self.chat_search_hits.clone();
                            self.open_image_lightbox(&items, &mid, &thumb_u, &file_u);
                        }
                        if advance_search_debounce(
                            ctx,
                            &mut self.chat_search_debounce_at,
                            trigger_search_now,
                            schedule_search_debounce,
                        ) {
                            self.trigger_in_chat_search();
                        }
                        if let Some((idx, hit)) = jump_hit {
                            self.chat_search_index = idx;
                            self.jump_to_message(conv.id.clone(), hit.msg_id, hit.timestamp_ms);
                        } else if let Some(delta) = step_delta {
                            let len = self.chat_search_hits.len();
                            if len > 0 {
                                let next_idx = if delta > 0 {
                                    (cur_idx + 1) % len
                                } else if cur_idx == 0 {
                                    len - 1
                                } else {
                                    cur_idx - 1
                                };
                                self.chat_search_index = next_idx;
                                let hit = self.chat_search_hits[next_idx].clone();
                                self.jump_to_message(conv.id.clone(), hit.msg_id, hit.timestamp_ms);
                            }
                        }
                    }
                }

                let visible_msgs: Vec<&ChatMessage> = msgs.iter().collect();

                let is_hist_loading = self.history_loading_convs.contains(&conv.id);
                let hist_note = self.history_notes.get(&conv.id).cloned();
                let mut trigger_older_history = false;
                let mut trigger_full_resync = false;
                let mut trigger_mobile_sync = false;
                let mut open_lightbox_target: Option<(String, String, String)> = None;

                let msg_scroll = ScrollArea::vertical()
                    .id_salt(("msg-scroll", &conv.id))
                    .max_height(avail_h)
                    .stick_to_bottom(
                        self.viewing_history_window_conv.as_deref() != Some(conv.id.as_str())
                            && self.jump_target_msg_id.is_none(),
                    )
                    .animated(false)
                    .auto_shrink([false, false]);
                msg_scroll.show(ui, |ui| {
                    ui.add_space(8.0);
                    ui.vertical_centered(|ui| {
                        if is_hist_loading {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    RichText::new("Đang tải lịch sử & media từ máy chủ Zalo...")
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                            });
                        } else if paint_pill_button(
                            ui,
                            "⬆ Tải lịch sử / ảnh & file cũ hơn",
                            false,
                            CornerRadius::same(10),
                            &t,
                        )
                        .on_hover_text("Đồng bộ thêm tin nhắn cloud, file và ảnh/link cũ hơn từ máy chủ Zalo")
                        .clicked()
                        {
                            trigger_older_history = true;
                        }
                        if let Some(note) = &hist_note {
                            ui.add_space(2.0);
                            ui.label(RichText::new(note).size(11.0).color(t.text_muted));
                        }
                    });
                    ui.add_space(6.0);

                    if msgs.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(32.0);
                            ui.label(
                                RichText::new("Chưa có tin nhắn cục bộ trong phiên này.\nTài khoản mới đăng nhập cần bấm 'Đồng bộ từ điện thoại' (hoặc xác nhận trên Zalo mobile) để kéo toàn bộ tin nhắn 1-1 & nhóm.")
                                    .size(13.0)
                                    .color(t.text_muted),
                            );
                            ui.add_space(12.0);
                            ui.horizontal(|ui| {
                                if paint_gradient_cta_button(
                                    ui,
                                    "Đồng bộ từ điện thoại",
                                    Vec2::new(172.0, 32.0),
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                                {
                                    trigger_mobile_sync = true;
                                }
                                if paint_pill_button(
                                    ui,
                                    "Đồng bộ sâu máy chủ",
                                    false,
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                                {
                                    trigger_full_resync = true;
                                }
                            });
                        });
                    } else if visible_msgs.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(28.0);
                            ui.label(
                                RichText::new("Không tìm thấy tin nhắn khớp từ khóa.")
                                    .size(13.0)
                                    .color(t.text_muted),
                            );
                        });
                    }
                    for m in visible_msgs {
                        let fetch_u = if is_visual_media_msg(m) {
                            best_preview_thumb_url_in_cache(
                                m,
                                &self.failed_images,
                                Some(&self.media_textures),
                            )
                            .to_string()
                        } else {
                            let tu = m.thumb_url.trim();
                            if !tu.is_empty() && !self.failed_images.contains(tu) {
                                tu.to_string()
                            } else {
                                String::new()
                            }
                        };
                        if !fetch_u.is_empty()
                            && is_safe_http_url(&fetch_u)
                            && !self.media_textures.contains_key(&fetch_u)
                        {
                            to_fetch_media.push(fetch_u);
                        }
                        let is_highlighted = self
                            .highlighted_msg
                            .as_ref()
                            .is_some_and(|(id, ts)| id == &m.msg_id && ts.elapsed().as_secs() < 6);
                        let bubble_rect = self.render_message_bubble(
                            ctx,
                            ui,
                            m,
                            conv.is_group,
                            t,
                            is_highlighted,
                            &mut pending_reply,
                            &mut pending_reaction,
                            &mut pending_undo,
                            &mut pending_forward,
                            &mut pending_delete,
                            &mut pending_ai_file,
                            &mut pending_ai_prompt,
                            &mut open_lightbox_target,
                            &mut open_map_target,
                            &mut pending_callback,
                            &mut to_fetch_media,
                            &mut retry_media_items,
                        );
                        if self.jump_target_msg_id.as_deref() == Some(m.msg_id.as_str()) {
                            ui.scroll_to_rect(bubble_rect, Some(Align::Center));
                            self.jump_target_msg_id = None;
                            self.jump_pending_load = false;
                        }
                    }
                    if !self.jump_pending_load && self.jump_target_msg_id.is_some() {
                        self.jump_target_msg_id = None;
                    }
                    ui.add_space(10.0);
                    if self.scroll_to_bottom_once {
                        ui.scroll_to_cursor_animation(
                            Some(Align::BOTTOM),
                            egui::style::ScrollAnimation::none(),
                        );
                        self.scroll_to_bottom_once = false;
                    }
                });

                if let Some((mid, thumb_u, file_u)) = open_lightbox_target {
                    self.open_image_lightbox(&msgs, &mid, &thumb_u, &file_u);
                }
                if let Some(coords) = open_map_target {
                    self.open_map_viewer(coords);
                }
                if let Some(is_video) = pending_callback {
                    self.trigger_call_for_conv(&conv, is_video);
                }

                if trigger_older_history {
                    let oldest_msg_id = msgs
                        .iter()
                        .find(|m| !m.msg_id.is_empty() && m.msg_id.chars().all(|c| c.is_ascii_digit()) && m.msg_id != "0")
                        .map(|m| m.msg_id.clone())
                        .unwrap_or_default();
                    self.history_loading_convs.insert(conv.id.clone());
                    let _ = self.worker.tx.send(UiCommand::LoadOlderHistory {
                        conv_id: conv.id.clone(),
                        peer_id: conv.peer_id.clone(),
                        is_group: conv.is_group,
                        oldest_msg_id,
                    });
                }
                if trigger_full_resync {
                    let _ = self.worker.tx.send(UiCommand::FullResync);
                }
                if trigger_mobile_sync {
                    let _ = self.worker.tx.send(UiCommand::SyncFromMobile);
                }

                // Floating Elevated Composer Dock
                Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        let dock_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 16 });
                        let dock_slot = ui.painter().add(Shape::Noop);
                        let dock_resp = Frame::new()
                            .fill(Color32::TRANSPARENT)
                            .corner_radius(dock_cr)
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                if let Some(err) = &self.send_error {
                                    ui.label(
                                        RichText::new(format!("Lỗi: {err}"))
                                            .size(11.5)
                                            .color(t.error_fg),
                                    );
                                }
                                if let Some((_, status_msg)) = self
                                    .upload_status
                                    .as_ref()
                                    .filter(|(cid, _)| cid == &conv.id)
                                {
                                    ui.horizontal(|ui| {
                                        ui.spinner();
                                        ui.label(
                                            RichText::new(status_msg)
                                                .size(11.5)
                                                .color(t.accent),
                                        );
                                    });
                                }

                                // Toolbar strip: Ảnh, File, Dán (Ctrl+V), Emoji, Sticker, Bản đồ + Cuối
                                let pill_r = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 9 });
                                let toolbar_w = ui.available_width().max(140.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(toolbar_w, 26.0),
                                    Layout::right_to_left(Align::TOP),
                                    |ui| {
                                        if paint_pill_button(ui, "Cuối", false, pill_r, &t)
                                            .on_hover_text("Cuộn xuống tin nhắn mới nhất")
                                            .clicked()
                                        {
                                            self.viewing_history_window_conv = None;
                                            self.jump_target_msg_id = None;
                                            self.jump_pending_load = false;
                                            self.load_around_req_id =
                                                self.load_around_req_id.wrapping_add(1);
                                            self.scroll_to_bottom_once = true;
                                            let _ = self.worker.tx.send(
                                                UiCommand::LoadLatestMessages {
                                                    conv_id: conv.id.clone(),
                                                },
                                            );
                                            ctx.request_repaint();
                                        }
                                        ui.with_layout(Layout::left_to_right(Align::TOP), |ui| {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                                if paint_pill_button(ui, "Ảnh", false, pill_r, &t)
                                                    .on_hover_text("Chọn hình ảnh từ máy tính để gửi")
                                                    .clicked()
                                                {
                                                    self.trigger_photo_picker(ctx, &conv);
                                                }
                                                if paint_pill_button(ui, "File", false, pill_r, &t)
                                                    .on_hover_text("Chọn tệp đính kèm từ máy tính để gửi")
                                                    .clicked()
                                                {
                                                    self.trigger_file_picker(ctx, &conv);
                                                }
                                                if paint_pill_button(
                                                    ui,
                                                    "Dán (Ctrl+V)",
                                                    false,
                                                    pill_r,
                                                    &t,
                                                )
                                                .on_hover_text("Dán ảnh chụp màn hình từ Clipboard")
                                                .clicked()
                                                    && !self.try_stage_clipboard_image(ctx, true)
                                                {
                                                    self.send_error = Some(
                                                        "Clipboard hiện chưa có ảnh".to_string(),
                                                    );
                                                }
                                                if paint_pill_button(
                                                    ui,
                                                    if self.show_emoji_picker {
                                                        "Đóng Emoji"
                                                    } else {
                                                        "Emoji"
                                                    },
                                                    self.show_emoji_picker,
                                                    pill_r,
                                                    &t,
                                                )
                                                .on_hover_text(
                                                    "Chọn và gửi biểu tượng cảm xúc đầy đủ màu",
                                                )
                                                .clicked()
                                                {
                                                    self.show_emoji_picker =
                                                        !self.show_emoji_picker;
                                                    if self.show_emoji_picker {
                                                        self.show_sticker_picker = false;
                                                    }
                                                }
                                                if paint_pill_button(
                                                    ui,
                                                    if self.show_sticker_picker {
                                                        "Đóng Sticker"
                                                    } else {
                                                        "Sticker"
                                                    },
                                                    self.show_sticker_picker,
                                                    pill_r,
                                                    &t,
                                                )
                                                .on_hover_text("Chọn và gửi sticker Zalo")
                                                .clicked()
                                                {
                                                    self.show_sticker_picker =
                                                        !self.show_sticker_picker;
                                                    if self.show_sticker_picker {
                                                        self.show_emoji_picker = false;
                                                    }
                                                    if self.show_sticker_picker
                                                        && !self
                                                            .sticker_packs
                                                            .contains_key(&self.active_sticker_cate)
                                                        && !self
                                                            .sticker_packs_loading
                                                            .contains(&self.active_sticker_cate)
                                                    {
                                                        self.sticker_packs_loading
                                                            .insert(self.active_sticker_cate);
                                                        let _ = self.worker.tx.send(
                                                            UiCommand::LoadStickerPack {
                                                                cate_id: self.active_sticker_cate,
                                                            },
                                                        );
                                                    }
                                                }
                                                if paint_pill_button(
                                                    ui,
                                                    "Bản đồ",
                                                    false,
                                                    pill_r,
                                                    &t,
                                                )
                                                .on_hover_text("Tìm kiếm, chọn ghim trên bản đồ OpenStreetMap và gửi vị trí")
                                                .clicked()
                                                {
                                                    self.open_map_picker(&conv);
                                                }
                                            });
                                        });
                                    },
                                );

                                if self.show_emoji_picker {
                                    self.render_emoji_picker(ctx, ui, t);
                                }

                                if self.show_sticker_picker {
                                    ui.add_space(6.0);
                                    let active_cate = self.active_sticker_cate;
                                    let packs = [(10130i64, "Bộ 1"), (10302, "Bộ 2"), (10047, "Bộ 3"), (14, "Động")];
                                    let mut switch_cate: Option<i64> = None;
                                    let mut retry_cate: Option<i64> = None;
                                    let mut clicked_sticker: Option<StickerItem> = None;

                                    Frame::new()
                                        .fill(t.card_bg)
                                        .stroke(Stroke::new(1.0_f32, t.border))
                                        .corner_radius(CornerRadius::same(t.card_radius))
                                        .inner_margin(Margin::symmetric(8, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                for (cid, label) in packs {
                                                    if ui.selectable_label(active_cate == cid, label).clicked() {
                                                        switch_cate = Some(cid);
                                                    }
                                                }
                                            });
                                            ui.add_space(4.0);
                                            let is_loading = self.sticker_packs_loading.contains(&active_cate);
                                            let pack_err = self.sticker_packs_error.get(&active_cate).cloned();
                                            let items = self.sticker_packs.get(&active_cate).cloned();
                                            ScrollArea::vertical()
                                                .id_salt(("sticker-picker-scroll", active_cate))
                                                .max_height(155.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    if is_loading && items.is_none() {
                                                        ui.horizontal(|ui| {
                                                            ui.spinner();
                                                            ui.label(RichText::new("Đang tải bộ sticker...").size(12.0));
                                                        });
                                                    } else if let Some(err) = pack_err {
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "Lỗi tải bộ sticker: {err}"
                                                                ))
                                                                .size(11.5)
                                                                .color(t.error_fg),
                                                            );
                                                            if paint_pill_button(
                                                                ui,
                                                                "Thử tải lại",
                                                                false,
                                                                CornerRadius::same(8),
                                                                &t,
                                                            )
                                                            .clicked()
                                                            {
                                                                retry_cate = Some(active_cate);
                                                            }
                                                        });
                                                    } else if let Some(list) = items {
                                                        if list.is_empty() {
                                                            ui.horizontal(|ui| {
                                                                ui.label(
                                                                    RichText::new("Không có sticker trong bộ này")
                                                                        .size(12.0)
                                                                        .color(t.text_muted),
                                                                );
                                                                if paint_pill_button(
                                                                    ui,
                                                                    "Tải lại",
                                                                    false,
                                                                    CornerRadius::same(8),
                                                                    &t,
                                                                )
                                                                .clicked()
                                                                {
                                                                    retry_cate = Some(active_cate);
                                                                }
                                                            });
                                                        } else {
                                                            ui.horizontal_wrapped(|ui| {
                                                                for item in &list {
                                                                    let prev_u = item.preview_url.trim();
                                                                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::click());
                                                                    if ui.is_rect_visible(rect.expand(120.0))
                                                                        && is_safe_http_url(prev_u)
                                                                        && !self.media_textures.contains_key(prev_u)
                                                                        && !self.failed_images.contains(prev_u)
                                                                    {
                                                                        to_fetch_media.push(prev_u.to_string());
                                                                    }
                                                                    if resp.hovered() {
                                                                        ui.painter().rect_filled(
                                                                            rect,
                                                                            CornerRadius::same(t.widget_radius),
                                                                            t.sidebar_item_hover,
                                                                        );
                                                                    }
                                                                    if let Some((tex, _)) = self.media_textures.get(prev_u) {
                                                                        ui.painter().image(
                                                                            tex.id(),
                                                                            rect.shrink(3.0),
                                                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                                                            Color32::WHITE,
                                                                        );
                                                                    } else {
                                                                        ui.painter().rect_stroke(
                                                                            rect.shrink(4.0),
                                                                            CornerRadius::same(t.widget_radius),
                                                                            Stroke::new(1.0_f32, t.text_muted),
                                                                            StrokeKind::Middle,
                                                                        );
                                                                    }
                                                                    if resp.clicked() {
                                                                        clicked_sticker = Some(item.clone());
                                                                    }
                                                                }
                                                            });
                                                        }
                                                    } else if !is_loading
                                                        && paint_pill_button(
                                                            ui,
                                                            "Tải bộ sticker",
                                                            false,
                                                            CornerRadius::same(8),
                                                            &t,
                                                        )
                                                        .clicked()
                                                    {
                                                        retry_cate = Some(active_cate);
                                                    }
                                                });
                                        });

                                    if let Some(cid) = retry_cate {
                                        self.sticker_packs.remove(&cid);
                                        self.sticker_packs_error.remove(&cid);
                                        if self.sticker_packs_loading.insert(cid) {
                                            let _ = self.worker.tx.send(UiCommand::LoadStickerPack { cate_id: cid });
                                        }
                                    }
                                    if let Some(cid) = switch_cate {
                                        self.active_sticker_cate = cid;
                                        if !self.sticker_packs.contains_key(&cid)
                                            && !self.sticker_packs_loading.contains(&cid)
                                        {
                                            self.sticker_packs_error.remove(&cid);
                                            self.sticker_packs_loading.insert(cid);
                                            let _ = self.worker.tx.send(UiCommand::LoadStickerPack { cate_id: cid });
                                        }
                                    }
                                    if let Some(st_item) = clicked_sticker {
                                        let _ = self.worker.tx.send(UiCommand::SendSticker {
                                            conv_id: conv.id.clone(),
                                            peer_id: conv.peer_id.clone(),
                                            is_group: conv.is_group,
                                            sticker_id: st_item.id,
                                            cate_id: if st_item.cate_id > 0 { st_item.cate_id } else { active_cate },
                                            stype: st_item.stype,
                                            preview_url: st_item.preview_url,
                                        });
                                        self.show_sticker_picker = false;
                                    }
                                }

                                if let Some(target) = self.reply_target.clone() {
                                    ui.add_space(6.0);
                                    Frame::new()
                                        .fill(t.quote_bg)
                                        .corner_radius(CornerRadius::same(t.widget_radius))
                                        .inner_margin(Margin::symmetric(10, 5))
                                        .show(ui, |ui| {
                                            let row_w = ui.available_width().max(120.0);
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(row_w, 20.0),
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if paint_ghost_chip(
                                                        ui,
                                                        "Hủy",
                                                        t.text_muted,
                                                        t.sidebar_item_hover,
                                                        6,
                                                    )
                                                    .clicked()
                                                    {
                                                        self.reply_target = None;
                                                    }
                                                    ui.with_layout(
                                                        Layout::left_to_right(Align::Center),
                                                        |ui| {
                                                            let who = if target.is_self {
                                                                "Bạn".to_string()
                                                            } else if !target.sender_name.is_empty() {
                                                                target.sender_name.clone()
                                                            } else {
                                                                conv.name.clone()
                                                            };
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(format!(
                                                                        "Trả lời {who}: {}",
                                                                        target.content
                                                                    ))
                                                                    .size(12.0)
                                                                    .color(t.accent),
                                                                )
                                                                .truncate(),
                                                            );
                                                        },
                                                    );
                                                },
                                            );
                                        });
                                }

                                let mut clear_staged = false;
                                if let Some(staged) = &self.staged_photo {
                                    ui.add_space(6.0);
                                    let (clicked_clear, _, _) =
                                        render_staged_photo_banner(ui, staged, &t);
                                    clear_staged = clicked_clear;
                                }
                                if clear_staged {
                                    self.staged_photo = None;
                                }

                                ui.add_space(7.0);
                                ui.horizontal(|ui| {
                                    let input_w = (ui.available_width() - 90.0).max(120.0);
                                    let draft_id = egui::Id::new(("draft-input", &conv.id));
                                    let ime_committed_this_frame = ctx.input(|i| {
                                        i.events.iter().any(|ev| {
                                            matches!(ev, egui::Event::Ime(egui::ImeEvent::Commit(_)))
                                        })
                                    });
                                    let enter_pressed = self.lightbox.is_none()
                                        && !self.ime_composing
                                        && !ime_committed_this_frame
                                        && ctx.memory(|m| m.focused() == Some(draft_id))
                                        && ctx.input_mut(|i| {
                                            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                        });
                                    if enter_pressed {
                                        while self.draft_text.ends_with('\n') || self.draft_text.ends_with('\r') {
                                            self.draft_text.pop();
                                        }
                                        self.submit_draft(ctx);
                                    }

                                    let is_focused = self.lightbox.is_none()
                                        && ctx.memory(|m| m.focused() == Some(draft_id));
                                    let input_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 12 });
                                    let input_border = if is_focused { t.accent } else { t.border };
                                    let te_resp = Frame::new()
                                        .fill(t.input_bg)
                                        .stroke(Stroke::new(1.0_f32, input_border))
                                        .corner_radius(input_cr)
                                        .inner_margin(Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            let te = egui::TextEdit::multiline(&mut self.draft_text)
                                                .id(draft_id)
                                                .frame(false)
                                                .hint_text(format!(
                                                    "Nhập tin nhắn tới {}... (Enter gửi • Shift+Enter xuống dòng)",
                                                    conv.name
                                                ))
                                                .interactive(self.lightbox.is_none())
                                                .desired_rows(2)
                                                .desired_width((input_w - 22.0).max(96.0));
                                            ui.add(te)
                                        });
                                    let resp = te_resp.inner;
                                    if enter_pressed {
                                        resp.request_focus();
                                    }

                                    if resp.changed() && self.last_typing_sent.elapsed().as_secs() >= 5 {
                                        self.last_typing_sent = Instant::now();
                                        let _ = self.worker.tx.send(UiCommand::SendTyping {
                                            peer_id: conv.peer_id.clone(),
                                            is_group: conv.is_group,
                                        });
                                    }

                                    let can_paste_image = resp.has_focus()
                                        || (!self.any_modal_open()
                                            && ctx.memory(|m| m.focused()).is_none());
                                    if can_paste_image
                                        && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::V))
                                    {
                                        let _ = self.try_stage_clipboard_image(ctx, false);
                                    }

                                    let send_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 12 });
                                    if paint_gradient_cta_button(
                                        ui,
                                        "Gửi",
                                        Vec2::new(78.0, 42.0),
                                        send_cr,
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        self.submit_draft(ctx);
                                        resp.request_focus();
                                    }
                                });
                            });
                        paint_elevated_card_bg(
                            ui.painter(),
                            dock_slot,
                            dock_resp.response.rect,
                            dock_cr,
                            t.surface_glass,
                            Stroke::new(1.0_f32, t.border),
                            Some((t.shadow_color, 14, [0, 3])),
                        );
                    });

                if let Some(m) = pending_reply {
                    self.reply_target = Some(m);
                }
                if let Some((m, r_icon, r_type)) = pending_reaction {
                    let _ = self.worker.tx.send(UiCommand::SendReaction {
                        conv_id: conv.id.clone(),
                        peer_id: conv.peer_id.clone(),
                        is_group: conv.is_group,
                        msg_id: m.msg_id,
                        cli_msg_id: m.cli_msg_id,
                        msg_type: m.msg_type,
                        r_icon: r_icon.to_string(),
                        r_type,
                    });
                }
                if let Some(m) = pending_undo {
                    let _ = self.worker.tx.send(UiCommand::UndoMessage {
                        conv_id: conv.id.clone(),
                        peer_id: conv.peer_id.clone(),
                        is_group: conv.is_group,
                        msg_id: m.msg_id,
                        cli_msg_id: m.cli_msg_id,
                    });
                }
                if let Some(m) = pending_forward {
                    self.forward_modal = Some(ForwardModalState {
                        msg: m,
                        filter: String::new(),
                        selected_conv_ids: HashSet::new(),
                    });
                }
                if let Some(m) = pending_delete {
                    let _ = self.worker.tx.send(UiCommand::DeleteMessageOnlyMe {
                        conv_id: conv.id.clone(),
                        peer_id: conv.peer_id.clone(),
                        is_group: conv.is_group,
                        msg: Box::new(m),
                    });
                }
                if let Some((m, action)) = pending_ai_file {
                    self.trigger_zalo_file_ai(&m, action);
                }
                if let Some(m) = pending_ai_prompt {
                    let snippet = if m.content.trim().is_empty() {
                        m.file_url.clone()
                    } else {
                        m.content.clone()
                    };
                    self.ai_mode = AiChatMode::Chat;
                    self.ai_draft = format!(
                        "Hãy giải thích hoặc dịch nội dung tin nhắn sau sang Tiếng Việt:\n\n{snippet}"
                    );
                    self.select_conversation(AI_CONV_ID.to_string());
                }
            });

        for u in to_fetch_media {
            self.request_image_once(&u, false);
        }
        for (tu, fu, is_vid) in retry_media_items {
            self.retry_failed_media(&tu, &fu, is_vid);
        }
    }

    fn ensure_unicode_fonts_for_ui(&mut self, ctx: &egui::Context, msgs: &[ChatMessage]) {
        if !self.fonts_dirty || (self.font_state.cjk_loaded && self.font_state.hangul_loaded) {
            self.fonts_dirty = false;
            return;
        }
        self.fonts_dirty = false;
        let mut need_cjk = self.font_state.cjk_loaded;
        let mut need_hangul = self.font_state.hangul_loaded;
        fn scan_str(s: &str, need_cjk: &mut bool, need_hangul: &mut bool) {
            if !*need_cjk && contains_cjk(s) {
                *need_cjk = true;
            }
            if !*need_hangul && contains_hangul(s) {
                *need_hangul = true;
            }
        }
        for c in &self.conversations {
            scan_str(&c.name, &mut need_cjk, &mut need_hangul);
            scan_str(&c.last_message, &mut need_cjk, &mut need_hangul);
            if need_cjk && need_hangul {
                break;
            }
        }
        if !(need_cjk && need_hangul) {
            for m in msgs {
                scan_str(&m.content, &mut need_cjk, &mut need_hangul);
                scan_str(&m.sender_name, &mut need_cjk, &mut need_hangul);
                scan_str(&m.quote_preview, &mut need_cjk, &mut need_hangul);
                if need_cjk && need_hangul {
                    break;
                }
            }
        }
        if need_cjk != self.font_state.cjk_loaded || need_hangul != self.font_state.hangul_loaded {
            self.font_state.cjk_loaded = need_cjk;
            self.font_state.hangul_loaded = need_hangul;
            install_system_fonts(ctx, need_cjk, need_hangul);
        }
    }

    fn get_or_render_emoji_tex(
        &mut self,
        ctx: &egui::Context,
        emoji: &str,
    ) -> Option<TextureHandle> {
        if let Some(tex) = self.emoji_textures.get(emoji) {
            return Some(tex.clone());
        }
        let renderer = self.emoji_renderer.as_mut()?;
        let (w, h, rgba) = renderer.render_rgba(emoji)?;
        let color_img = ColorImage::from_rgba_unmultiplied([w, h], &rgba);
        let tex = ctx.load_texture(format!("emj:{emoji}"), color_img, TextureOptions::LINEAR);
        self.emoji_textures.insert(emoji.to_string(), tex.clone());
        self.emoji_order.retain(|k| k != emoji);
        self.emoji_order.push_back(emoji.to_string());
        while self.emoji_order.len() > MAX_EMOJI_CACHE {
            if let Some(old) = self.emoji_order.pop_front() {
                self.emoji_textures.remove(&old);
            }
        }
        Some(tex)
    }

    fn paint_inline_emoji(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        emoji: &str,
        size_px: f32,
        fallback_color: Color32,
    ) {
        if let Some(tex) = self.get_or_render_emoji_tex(ctx, emoji) {
            ui.image((tex.id(), Vec2::splat(size_px)));
        } else {
            ui.label(RichText::new(emoji).size(size_px).color(fallback_color));
        }
    }

    fn render_rich_text_line(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        line: &str,
        style: RichTextStyle,
    ) {
        let tokens = tokenize_rich_text(line);
        if tokens.is_empty() {
            ui.add_space(style.font_size * 0.45);
            return;
        }
        if tokens.len() == 1 {
            if let RichToken::Text(t) = &tokens[0] {
                ui.label(RichText::new(t).size(style.font_size).color(style.text_color));
                return;
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(0.0, 2.0);
            for tok in &tokens {
                match tok {
                    RichToken::Text(t) => {
                        for chunk in t.split_inclusive(char::is_whitespace) {
                            ui.label(
                                RichText::new(chunk)
                                    .size(style.font_size)
                                    .color(style.text_color),
                            );
                        }
                    }
                    RichToken::Link { display, url } => {
                        let resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(display)
                                        .size(style.font_size)
                                        .color(style.link_color)
                                        .underline(),
                                )
                                .sense(Sense::click()),
                            )
                            .on_hover_text(url);
                        if resp.clicked() {
                            self.open_external_url(url);
                        }
                    }
                    RichToken::Emoji(e) => {
                        ui.add_space(1.5);
                        self.paint_inline_emoji(ctx, ui, e, style.emoji_px, style.text_color);
                        ui.add_space(1.5);
                    }
                }
            }
        });
    }

    fn render_rich_text_block(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        text: &str,
        font_size: f32,
        text_color: Color32,
        link_color: Color32,
    ) {
        let full_tokens = tokenize_rich_text(text);
        if let Some(count) = emoji_only_count(&full_tokens) {
            if count <= 3 {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    for tok in &full_tokens {
                        if let RichToken::Emoji(e) = tok {
                            self.paint_inline_emoji(ctx, ui, e, 30.0, text_color);
                        }
                    }
                });
                return;
            }
        }
        let style = RichTextStyle {
            font_size,
            emoji_px: (font_size + 3.5).max(16.0),
            text_color,
            link_color,
        };
        for line in text.split('\n') {
            self.render_rich_text_line(ctx, ui, line, style);
        }
    }

    fn record_recent_emoji(&mut self, insert: &str) {
        let item = insert.trim().to_string();
        if item.is_empty() {
            return;
        }
        self.recent_emojis.retain(|x| x != &item);
        self.recent_emojis.insert(0, item);
        self.recent_emojis.truncate(24);
        save_recent_emojis(self.recent_emojis.clone());
    }

    fn render_emoji_picker(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, t: ThemeSpec) {
        ui.add_space(4.0);
        let categories = emoji_categories();
        let active_tab = self.active_emoji_tab.min(categories.len());
        let mut chosen_insert: Option<String> = None;

        Frame::new()
            .fill(t.card_bg)
            .stroke(Stroke::new(1.0_f32, t.border))
            .corner_radius(CornerRadius::same(t.card_radius))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if ui.selectable_label(active_tab == 0, "Gần đây").clicked() {
                        self.active_emoji_tab = 0;
                    }
                    for (idx, cat) in categories.iter().enumerate() {
                        if ui
                            .selectable_label(active_tab == idx + 1, cat.label)
                            .clicked()
                        {
                            self.active_emoji_tab = idx + 1;
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.emoji_search)
                            .id(egui::Id::new("lvz_emoji_search_input"))
                            .hint_text("Tìm emoji...")
                            .interactive(self.lightbox.is_none())
                            .desired_width(115.0),
                    );
                });
                ui.add_space(4.0);
                let q = self.emoji_search.trim().to_lowercase();

                ScrollArea::vertical()
                    .id_salt(("emoji-picker-scroll", active_tab))
                    .max_height(155.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let entries: Vec<(String, String, String)> = if !q.is_empty() {
                            categories
                                .iter()
                                .flat_map(|c| c.items.iter())
                                .filter(|e| {
                                    e.keywords.contains(&q)
                                        || e.insert.to_lowercase().contains(&q)
                                        || e.glyph.contains(&q)
                                })
                                .map(|e| (e.glyph.to_string(), e.insert.to_string(), e.insert.to_string()))
                                .collect()
                        } else if active_tab == 0 {
                            self.recent_emojis
                                .iter()
                                .map(|ins| {
                                    let display_glyph = tokenize_rich_text(ins)
                                        .into_iter()
                                        .find_map(|tok| match tok {
                                            RichToken::Emoji(e) => Some(e),
                                            _ => None,
                                        })
                                        .unwrap_or_else(|| ins.clone());
                                    (display_glyph, ins.clone(), ins.clone())
                                })
                                .collect()
                        } else {
                            categories[active_tab - 1]
                                .items
                                .iter()
                                .map(|e| (e.glyph.to_string(), e.insert.to_string(), e.insert.to_string()))
                                .collect()
                        };

                        if entries.is_empty() {
                            ui.label(
                                RichText::new("Không có emoji khớp từ khóa.")
                                    .size(12.0)
                                    .color(t.text_muted),
                            );
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                                for (glyph, insert, tip) in &entries {
                                    let (rect, resp) =
                                        ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
                                    if resp.hovered() {
                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(t.widget_radius),
                                            t.sidebar_item_hover,
                                        );
                                    }
                                    if let Some(tex) = self.get_or_render_emoji_tex(ctx, glyph) {
                                        ui.painter().image(
                                            tex.id(),
                                            rect.shrink(4.0),
                                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                            Color32::WHITE,
                                        );
                                    } else {
                                        ui.painter().text(
                                            rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            glyph,
                                            egui::FontId::proportional(20.0),
                                            t.text_primary,
                                        );
                                    }
                                    let clicked = resp.clicked();
                                    resp.on_hover_text(tip);
                                    if clicked {
                                        chosen_insert = Some(insert.clone());
                                    }
                                }
                            });
                        }
                    });
            });

        if let Some(ins) = chosen_insert {
            self.draft_text.push_str(&ins);
            self.record_recent_emoji(&ins);
        }
    }

    fn open_image_lightbox(
        &mut self,
        msgs: &[ChatMessage],
        target_msg_id: &str,
        thumb_url: &str,
        file_url: &str,
    ) {
        self.open_image_lightbox_scoped(msgs, "", target_msg_id, thumb_url, file_url);
    }

    fn open_image_lightbox_scoped(
        &mut self,
        msgs: &[ChatMessage],
        target_conv_id: &str,
        target_msg_id: &str,
        thumb_url: &str,
        file_url: &str,
    ) {
        let target_conv = target_conv_id.trim();
        let target_mid = target_msg_id.trim();
        let target_thumb = thumb_url.trim();
        let target_file = file_url.trim();

        let mut items: Vec<LightboxItem> = msgs
            .iter()
            .filter(|m| {
                (target_conv.is_empty() || m.conv_id == target_conv)
                    && is_photo_msg_type(&m.msg_type)
                    && (!m.file_url.trim().is_empty() || !m.thumb_url.trim().is_empty())
            })
            .map(|m| LightboxItem {
                conv_id: m.conv_id.clone(),
                msg_id: m.msg_id.clone(),
                thumb_url: m.thumb_url.trim().to_string(),
                file_url: m.file_url.trim().to_string(),
                title: m.content.clone(),
                failed_urls: HashSet::new(),
            })
            .collect();

        let target_idx = if !target_mid.is_empty() {
            items.iter().position(|it| {
                (target_conv.is_empty() || it.conv_id == target_conv) && it.msg_id == target_mid
            })
        } else {
            None
        }
        .or_else(|| {
            items.iter().position(|it| {
                (target_conv.is_empty() || it.conv_id == target_conv)
                    && ((!target_file.is_empty() && it.file_url == target_file)
                        || (!target_thumb.is_empty() && it.thumb_url == target_thumb))
            })
        })
        .unwrap_or_else(|| {
            items.push(LightboxItem {
                conv_id: target_conv.to_string(),
                msg_id: target_mid.to_string(),
                thumb_url: target_thumb.to_string(),
                file_url: target_file.to_string(),
                title: "[Hình ảnh]".to_string(),
                failed_urls: HashSet::new(),
            });
            items.len() - 1
        });

        let target_url = items[target_idx]
            .best_url(&self.failed_images, &self.media_textures)
            .to_string();
        let is_local_cached =
            is_local_media_url(&target_url) && self.media_textures.contains_key(target_url.as_str());
        let needs_fetch = is_safe_http_url(&target_url);
        let mut tried_urls = HashSet::new();
        let initial_err = if needs_fetch {
            tried_urls.insert(target_url.clone());
            let _ = self
                .worker
                .tx
                .send(UiCommand::FetchFullImage { url: target_url.clone() });
            None
        } else if is_local_cached {
            None
        } else {
            Some("Không có liên kết hình ảnh hợp lệ.".to_string())
        };

        self.lightbox = Some(ImageLightboxState {
            items,
            index: target_idx,
            active_url: target_url,
            tried_urls,
            loading: needs_fetch,
            error: initial_err,
            full_tex: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            status_note: None,
            wheel_accum: 0.0,
            last_wheel_zoom: None,
            took_focus: false,
            last_top_bar_rect: Rect::NOTHING,
            last_view_rect: Rect::NOTHING,
            last_img_rect: None,
            last_card_rect: None,
        });
    }

    fn switch_lightbox_index(&mut self, next_idx: usize) {
        let Some(lb) = &mut self.lightbox else {
            return;
        };
        if next_idx >= lb.items.len() {
            return;
        }
        lb.index = next_idx;
        lb.zoom = 1.0;
        lb.pan = Vec2::ZERO;
        lb.status_note = None;
        lb.error = None;
        lb.tried_urls = lb.items[next_idx].failed_urls.clone();
        lb.wheel_accum = 0.0;
        let url = lb.items[next_idx]
            .best_url(&self.failed_images, &self.media_textures)
            .to_string();
        lb.active_url = url.clone();
        let has_matching = lb
            .full_tex
            .as_ref()
            .is_some_and(|ft| ft.url.trim() == url.trim() && !url.trim().is_empty());
        if !has_matching {
            lb.full_tex = None;
            let is_local_cached =
                is_local_media_url(&url) && self.media_textures.contains_key(url.as_str());
            let needs_fetch = is_safe_http_url(&url);
            lb.loading = needs_fetch;
            if needs_fetch {
                lb.tried_urls.insert(url.clone());
                let _ = self.worker.tx.send(UiCommand::FetchFullImage { url });
            } else if is_local_cached {
                lb.error = None;
            } else if lb.items[next_idx].has_any_http_url() {
                lb.error = Some("Ảnh không tải được trước đó. Bấm Thử tải lại để thử lại.".to_string());
            } else {
                lb.error = Some("Không có liên kết hình ảnh hợp lệ.".to_string());
            }
        } else {
            lb.loading = false;
        }
    }

    fn retry_active_lightbox_image(&mut self) {
        let Some(item) = self
            .lightbox
            .as_ref()
            .and_then(|lb| lb.items.get(lb.index).cloned())
        else {
            return;
        };
        for raw in [item.file_url.trim(), item.thumb_url.trim()] {
            if !raw.is_empty() {
                self.clear_failed_image(raw);
                self.requested_images.remove(&format!("m:{raw}"));
            }
        }
        if let Some(lb) = &mut self.lightbox {
            if let Some(cur) = lb.items.get_mut(lb.index) {
                cur.failed_urls.clear();
            }
            let target_url = lb.items[lb.index]
                .best_url(&self.failed_images, &self.media_textures)
                .to_string();
            let is_local_cached =
                is_local_media_url(&target_url) && self.media_textures.contains_key(target_url.as_str());
            lb.tried_urls.clear();
            lb.full_tex = None;
            lb.error = None;
            lb.status_note = None;
            lb.active_url = target_url.clone();
            if is_safe_http_url(&target_url) {
                lb.tried_urls.insert(target_url.clone());
                lb.loading = true;
                let _ = self
                    .worker
                    .tx
                    .send(UiCommand::FetchFullImage { url: target_url });
            } else if is_local_cached {
                lb.loading = false;
                lb.error = None;
            } else {
                lb.loading = false;
                lb.error = Some("Không có liên kết hình ảnh hợp lệ.".to_string());
            }
        }
    }

    fn render_image_lightbox(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.lightbox = None;
            return;
        }

        let total = self.lightbox.as_ref().map(|l| l.items.len()).unwrap_or(0);
        if total == 0 {
            self.lightbox = None;
            return;
        }
        let cur_idx = self.lightbox.as_ref().map(|l| l.index).unwrap_or(0);
        if cur_idx > 0
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft))
        {
            self.switch_lightbox_index(cur_idx - 1);
        } else if cur_idx + 1 < total
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
        {
            self.switch_lightbox_index(cur_idx + 1);
        }

        let mut close_req = false;
        let mut step_req: Option<usize> = None;
        let mut retry_clicked = false;
        let mut copy_clicked = false;
        let mut save_clicked = false;
        let screen_rect = ctx.screen_rect();

        egui::Area::new(egui::Id::new("lvz-image-lightbox"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen_rect.min)
            .show(ctx, |ui| {
                ui.set_min_size(screen_rect.size());
                ui.painter().rect_filled(
                    screen_rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(6, 9, 15, 232),
                );

                let Some(lb) = &mut self.lightbox else {
                    return;
                };
                if !lb.took_focus {
                    if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                        ctx.memory_mut(|m| m.surrender_focus(focused_id));
                    }
                    lb.took_focus = true;
                }
                let item = lb.items[lb.index].clone();
                let active_url = lb.active_url.clone();

                let tex_info: Option<LightboxTex> =
                    if let Some(ft) = &lb.full_tex {
                        if ft.url.trim() == active_url.trim() && !active_url.trim().is_empty() {
                            Some(LightboxTex {
                                tex: ft.tex.clone(),
                                size: ft.size,
                                full_dims: Some((ft.width, ft.height)),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                    .or_else(|| {
                        self.media_textures
                            .get(item.thumb_url.trim())
                            .or_else(|| self.media_textures.get(active_url.trim()))
                            .or_else(|| self.media_textures.get(item.file_url.trim()))
                            .map(|(tex, sz)| LightboxTex {
                                tex: tex.clone(),
                                size: *sz,
                                full_dims: None,
                            })
                    });

                let top_bar_resp = Frame::new()
                    .fill(t.header_bg)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        let bar_w = (screen_rect.width() - 30.0).max(200.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(bar_w, 0.0),
                            Layout::right_to_left(Align::TOP),
                            |ui| {
                                if ui.button("Đóng (Esc)").clicked() {
                                    close_req = true;
                                }
                                let left_w = ui.available_width().max(80.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(left_w, 0.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Ảnh {}/{}",
                                                    lb.index + 1,
                                                    total
                                                ))
                                                .size(13.0)
                                                .strong()
                                                .color(t.text_primary),
                                            );
                                            let item_title = item.title.trim();
                                            if !item_title.is_empty() && item_title != "[Hình ảnh]"
                                            {
                                                let max_ch = if screen_rect.width() < 920.0 {
                                                    20
                                                } else {
                                                    36
                                                };
                                                ui.label(
                                                    RichText::new(clamp_ui_text(
                                                        item_title, max_ch,
                                                    ))
                                                    .size(11.5)
                                                    .color(t.text_muted),
                                                );
                                            }
                                            if let Some(LightboxTex {
                                                full_dims: Some((w, h)),
                                                ..
                                            }) = &tex_info
                                            {
                                                ui.label(
                                                    RichText::new(format!("{w}×{h}px"))
                                                        .size(11.5)
                                                        .color(t.text_muted),
                                                );
                                            } else if lb.loading {
                                                ui.spinner();
                                                ui.label(
                                                    RichText::new("Đang tải ảnh gốc...")
                                                        .size(11.5)
                                                        .color(t.accent),
                                                );
                                            }
                                            if lb.index > 0 && ui.small_button("◀ Trước").clicked()
                                            {
                                                step_req = Some(lb.index - 1);
                                            }
                                            if lb.index + 1 < total
                                                && ui.small_button("Sau ▶").clicked()
                                            {
                                                step_req = Some(lb.index + 1);
                                            }
                                            ui.separator();
                                            if ui.small_button("−").on_hover_text("Thu nhỏ").clicked()
                                            {
                                                lb.zoom = (lb.zoom / 1.25).clamp(0.25, 5.0);
                                            }
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}%",
                                                    (lb.zoom * 100.0).round() as i32
                                                ))
                                                .size(11.5)
                                                .color(t.text_primary),
                                            );
                                            if ui
                                                .small_button("+")
                                                .on_hover_text("Phóng to")
                                                .clicked()
                                            {
                                                lb.zoom = (lb.zoom * 1.25).clamp(0.25, 5.0);
                                            }
                                            if ui.small_button("Vừa màn").clicked() {
                                                lb.zoom = 1.0;
                                                lb.pan = Vec2::ZERO;
                                            }
                                            let has_full_rgba = lb.full_tex.as_ref().is_some_and(|ft| {
                                                ft.url.trim() == active_url.trim()
                                                    && !active_url.trim().is_empty()
                                            });
                                            if has_full_rgba {
                                                if ui.small_button("Sao chép ảnh").clicked() {
                                                    copy_clicked = true;
                                                }
                                                let saving = self
                                                    .save_dialog_in_flight
                                                    .load(Ordering::Acquire);
                                                if ui
                                                    .add_enabled(
                                                        !saving,
                                                        egui::Button::new("Lưu ảnh PNG").small(),
                                                    )
                                                    .clicked()
                                                {
                                                    save_clicked = true;
                                                }
                                            } else if !lb.loading
                                                && item.has_any_http_url()
                                                && ui.small_button("Thử tải lại").clicked()
                                            {
                                                retry_clicked = true;
                                            }
                                            if let Some(note) = &lb.status_note {
                                                ui.label(
                                                    RichText::new(note)
                                                        .size(11.5)
                                                        .color(t.online_dot),
                                                );
                                            }
                                            if let Some(err) = &lb.error {
                                                ui.label(
                                                    RichText::new(clamp_ui_text(err, 64))
                                                        .size(11.5)
                                                        .color(t.error_fg),
                                                );
                                            }
                                        });
                                    },
                                );
                            },
                        );
                    });

                let view_top = top_bar_resp
                    .response
                    .rect
                    .bottom()
                    .max(screen_rect.top() + 44.0)
                    .min(screen_rect.bottom());
                let view_rect = Rect::from_min_max(
                    Pos2::new(screen_rect.left(), view_top),
                    screen_rect.max,
                );
                let vp_resp = ui.allocate_rect(view_rect, Sense::click_and_drag());
                if vp_resp.dragged() {
                    lb.pan += vp_resp.drag_delta();
                }
                if vp_resp.hovered() {
                    let raw_y = ctx.input(|i| i.raw_scroll_delta.y);
                    let can_step = lb
                        .last_wheel_zoom
                        .is_none_or(|ts| ts.elapsed() >= Duration::from_millis(40));
                    let step = consume_wheel_zoom_steps(&mut lb.wheel_accum, raw_y, 24.0, can_step);
                    if step != 0 {
                        let factor = if step > 0 { 1.18 } else { 1.0 / 1.18 };
                        lb.zoom = (lb.zoom * factor).clamp(0.25, 5.0);
                        lb.last_wheel_zoom = Some(Instant::now());
                    }
                }
                let inside_img_now = tex_info.as_ref().is_some_and(|ti| {
                    let max_box = view_rect.size() * 0.88;
                    let base_scale = (max_box.x / ti.size.x.max(1.0))
                        .min(max_box.y / ti.size.y.max(1.0))
                        .min(1.6);
                    let disp = ti.size * (base_scale * lb.zoom);
                    let pan = clamp_lightbox_pan(lb.pan, disp, view_rect.size());
                    let img_r = Rect::from_center_size(view_rect.center() + pan, disp);
                    vp_resp
                        .interact_pointer_pos()
                        .is_some_and(|p| img_r.contains(p))
                });
                if vp_resp.double_clicked() && inside_img_now {
                    if (lb.zoom - 1.0).abs() < 0.15 {
                        lb.zoom = 2.0;
                    } else {
                        lb.zoom = 1.0;
                        lb.pan = Vec2::ZERO;
                    }
                }

                let mut img_rect_opt: Option<Rect> = None;
                let mut card_rect_opt: Option<Rect> = None;

                if view_rect.width() > 2.0 && view_rect.height() > 2.0 {
                    if let Some(LightboxTex { tex, size: sz, .. }) = tex_info {
                        let max_box = view_rect.size() * 0.88;
                        let base_scale = (max_box.x / sz.x.max(1.0))
                            .min(max_box.y / sz.y.max(1.0))
                            .min(1.6);
                        let disp = sz * (base_scale * lb.zoom);
                        lb.pan = clamp_lightbox_pan(lb.pan, disp, view_rect.size());
                        let img_rect = Rect::from_center_size(view_rect.center() + lb.pan, disp);
                        img_rect_opt = Some(img_rect);
                        ui.painter().with_clip_rect(view_rect).image(
                            tex.id(),
                            img_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else if lb.loading {
                        let box_w = (view_rect.width() - 40.0).clamp(160.0, 320.0);
                        let box_h = (view_rect.height() - 16.0).clamp(48.0, 84.0);
                        let center_rect =
                            Rect::from_center_size(view_rect.center(), Vec2::new(box_w, box_h));
                        let card_r = ui
                            .allocate_new_ui(egui::UiBuilder::new().max_rect(center_rect), |ui| {
                                ui.vertical_centered(|ui| {
                                    Frame::new()
                                        .fill(t.card_bg)
                                        .stroke(Stroke::new(1.0_f32, t.border))
                                        .corner_radius(CornerRadius::same(t.card_radius.max(10)))
                                        .inner_margin(Margin::symmetric(18, 12))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label(
                                                    RichText::new("Đang tải hình ảnh...")
                                                        .size(14.0)
                                                        .strong()
                                                        .color(t.text_primary),
                                                );
                                            });
                                        })
                                        .response
                                        .rect
                                })
                                .inner
                            })
                            .inner;
                        card_rect_opt = Some(card_r);
                    } else {
                        let err_text = lb
                            .error
                            .as_deref()
                            .unwrap_or("Không tải được hình ảnh.");
                        let box_w = (view_rect.width() - 40.0).clamp(180.0, 440.0);
                        let box_h = (view_rect.height() - 16.0).clamp(80.0, 172.0);
                        let center_rect =
                            Rect::from_center_size(view_rect.center(), Vec2::new(box_w, box_h));
                        let card_r = ui
                            .allocate_new_ui(egui::UiBuilder::new().max_rect(center_rect), |ui| {
                                ui.vertical_centered(|ui| {
                                    Frame::new()
                                        .fill(t.card_bg)
                                        .stroke(Stroke::new(1.0_f32, t.border))
                                        .corner_radius(CornerRadius::same(t.card_radius.max(10)))
                                        .inner_margin(Margin::symmetric(20, 14))
                                        .show(ui, |ui| {
                                            ui.set_max_width((box_w - 40.0).max(120.0));
                                            ui.vertical_centered(|ui| {
                                                ui.label(
                                                    RichText::new("Không tải được hình ảnh")
                                                        .size(15.0)
                                                        .strong()
                                                        .color(t.error_fg),
                                                );
                                                ui.add_space(6.0);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(clamp_ui_text(err_text, 160))
                                                            .size(12.0)
                                                            .color(t.text_primary),
                                                    )
                                                    .wrap(),
                                                );
                                                ui.add_space(10.0);
                                                if item.has_any_http_url() {
                                                    if paint_gradient_cta_button(
                                                        ui,
                                                        "Thử tải lại",
                                                        Vec2::new(136.0, 32.0),
                                                        CornerRadius::same(10),
                                                        &t,
                                                    )
                                                    .clicked()
                                                    {
                                                        retry_clicked = true;
                                                    }
                                                } else if paint_pill_button(
                                                    ui,
                                                    "Đóng",
                                                    false,
                                                    CornerRadius::same(10),
                                                    &t,
                                                )
                                                .clicked()
                                                {
                                                    close_req = true;
                                                }
                                            });
                                        })
                                        .response
                                        .rect
                                })
                                .inner
                            })
                            .inner;
                        card_rect_opt = Some(card_r);
                    }
                }

                if vp_resp.clicked() && !vp_resp.dragged() && !retry_clicked {
                    if let Some(pos) = vp_resp.interact_pointer_pos() {
                        let inside_content = img_rect_opt.is_some_and(|r| r.contains(pos))
                            || card_rect_opt.is_some_and(|r| r.contains(pos));
                        if !inside_content {
                            close_req = true;
                        }
                    }
                }
                lb.last_top_bar_rect = top_bar_resp.response.rect;
                lb.last_view_rect = view_rect;
                lb.last_img_rect = img_rect_opt;
                lb.last_card_rect = card_rect_opt;
            });

        if close_req {
            self.lightbox = None;
            return;
        }
        if let Some(next) = step_req {
            self.switch_lightbox_index(next);
            return;
        }
        if retry_clicked {
            self.retry_active_lightbox_image();
            return;
        }
        if copy_clicked {
            if let Some(lb) = &mut self.lightbox {
                if let Some(ft) = &lb.full_tex {
                    match copy_image_rgba_to_clipboard(ft.width, ft.height, &ft.rgba) {
                        Ok(()) => {
                            lb.status_note = Some("Đã chép ảnh vào clipboard!".to_string());
                            lb.error = None;
                        }
                        Err(e) => lb.error = Some(e),
                    }
                }
            }
        }
        if save_clicked {
            if self
                .save_dialog_in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                if let Some(lb) = &mut self.lightbox {
                    lb.status_note = Some("Hộp thoại lưu ảnh đang mở...".to_string());
                }
            } else if let Some(lb) = &mut self.lightbox {
                if let Some(ft) = &lb.full_tex {
                    let default_name = format!("lvz-photo-{}.png", lb.index + 1);
                    let w_u32 = ft.width as u32;
                    let h_u32 = ft.height as u32;
                    let rgba_arc = Arc::clone(&ft.rgba);
                    let guard_flag = Arc::clone(&self.save_dialog_in_flight);
                    let tx = self.picker_tx.clone();
                    let ctx_clone = ctx.clone();
                    lb.status_note = Some("Đang mở hộp thoại lưu ảnh...".to_string());
                    lb.error = None;
                    std::thread::spawn(move || {
                        let _guard = AtomicFlagGuard(guard_flag);
                        let result = save_image_png_dialog(&default_name, w_u32, h_u32, &rgba_arc);
                        let _ = tx.send(PickerResult::LightboxSaved { result });
                        ctx_clone.request_repaint();
                    });
                } else {
                    self.save_dialog_in_flight.store(false, Ordering::Release);
                }
            } else {
                self.save_dialog_in_flight.store(false, Ordering::Release);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_message_bubble(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        m: &ChatMessage,
        is_group: bool,
        t: ThemeSpec,
        is_highlighted: bool,
        pending_reply: &mut Option<ChatMessage>,
        pending_reaction: &mut Option<(ChatMessage, &'static str, i32)>,
        pending_undo: &mut Option<ChatMessage>,
        pending_forward: &mut Option<ChatMessage>,
        pending_delete: &mut Option<ChatMessage>,
        pending_ai_file: &mut Option<(ChatMessage, AiFileAction)>,
        pending_ai_prompt: &mut Option<ChatMessage>,
        open_lightbox: &mut Option<(String, String, String)>,
        open_map: &mut Option<MapCoords>,
        pending_callback: &mut Option<bool>,
        to_fetch_media: &mut Vec<String>,
        retry_media: &mut Vec<(String, String, bool)>,
    ) -> Rect {
        let (bubble_bg, bubble_border, content_color, meta_color) = if m.is_self {
            (
                t.self_bubble_bg,
                t.self_bubble_border,
                t.self_bubble_text,
                t.self_bubble_meta,
            )
        } else {
            (
                t.peer_bubble_bg,
                t.peer_bubble_border,
                t.peer_bubble_text,
                t.peer_bubble_meta,
            )
        };
        let frame_stroke = if is_highlighted {
            Stroke::new(2.2_f32, t.accent)
        } else {
            Stroke::new(1.0_f32, bubble_border)
        };
        let link_color = t.accent;
        let r = t.bubble_radius;
        let tail = (r / 3).max(4).min(r);
        let bubble_cr = if r >= 10 {
            CornerRadius {
                nw: r,
                ne: r,
                sw: if m.is_self { r } else { tail },
                se: if m.is_self { tail } else { r },
            }
        } else {
            CornerRadius::same(r)
        };
        let ghost_hover = if m.is_self {
            Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 26)
        } else {
            t.sidebar_item_hover
        };

        let layout = if m.is_self {
            Layout::right_to_left(Align::TOP)
        } else {
            Layout::left_to_right(Align::TOP)
        };

        let avail_bubble_space = ui.available_width().max(80.0);
        let bubble_max_w = (avail_bubble_space - 40.0).clamp(80.0, 470.0).min(avail_bubble_space);
        let inner_card_max_w = (bubble_max_w - 24.0).max(80.0);
        let outer = ui.with_layout(layout, |ui| {
            ui.add_space(16.0);
            let bg_slot = ui.painter().add(Shape::Noop);
            let frame_resp = Frame::new()
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .corner_radius(bubble_cr)
                .inner_margin(Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.set_max_width(bubble_max_w);
                    ui.vertical(|ui| {
                        if !m.is_self && is_group && !m.sender_name.is_empty() {
                            ui.label(
                                RichText::new(&m.sender_name)
                                    .size(11.5)
                                    .strong()
                                    .color(t.accent),
                            );
                        }
                        if !m.quote_preview.is_empty() {
                            let quote_resp = Frame::new()
                                .fill(t.quote_bg)
                                .corner_radius(CornerRadius::same(t.widget_radius.min(8)))
                                .inner_margin(Margin::symmetric(10, 4))
                                .show(ui, |ui| {
                                    self.render_rich_text_line(
                                        ctx,
                                        ui,
                                        &m.quote_preview,
                                        RichTextStyle {
                                            font_size: 11.5,
                                            emoji_px: 14.0,
                                            text_color: meta_color,
                                            link_color,
                                        },
                                    );
                                });
                            let qr = quote_resp.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(qr.min, Pos2::new(qr.left() + 3.0, qr.bottom())),
                                CornerRadius::same(2),
                                t.quote_bar,
                            );
                            ui.add_space(3.0);
                        }

                        if m.msg_type == "chat.sticker" {
                            let sticker_u = m.thumb_url.trim();
                            if let Some((tex, sz)) = self.media_textures.get(sticker_u).cloned()
                            {
                                let (_, frames, dur_ms) = parse_sprite_meta(sticker_u);
                                let frames_f = frames.max(1) as f32;
                                let frame_w = sz.x / frames_f;
                                let scale = (130.0_f32 / sz.y.max(1.0))
                                    .min(inner_card_max_w / frame_w.max(1.0))
                                    .min(1.0);
                                let disp = Vec2::new(frame_w * scale, sz.y * scale);
                                let (rect, _) = ui.allocate_exact_size(disp, Sense::hover());
                                if frames > 1 {
                                    let frame_ms = (dur_ms as u128).clamp(80, 1000);
                                    let idx = ((self.anim_start.elapsed().as_millis() / frame_ms)
                                        as usize)
                                        % (frames as usize);
                                    let u0 = idx as f32 / frames_f;
                                    let u1 = (idx + 1) as f32 / frames_f;
                                    ui.painter().image(
                                        tex.id(),
                                        rect,
                                        Rect::from_min_max(Pos2::new(u0, 0.0), Pos2::new(u1, 1.0)),
                                        Color32::WHITE,
                                    );
                                    if ui.is_rect_visible(rect) && ui.ctx().input(|i| i.focused) {
                                        ui.ctx().request_repaint_after(
                                            Duration::from_millis(frame_ms as u64),
                                        );
                                    }
                                } else {
                                    ui.painter().image(
                                        tex.id(),
                                        rect,
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                }
                                ui.add_space(4.0);
                            } else if !sticker_u.is_empty()
                                && self.failed_images.contains(sticker_u)
                            {
                                ui.label(
                                    RichText::new("[Sticker — không tải được ảnh]")
                                        .size(12.5)
                                        .color(meta_color),
                                );
                            } else if !sticker_u.is_empty() {
                                ui.label(
                                    RichText::new("Đang tải sticker...")
                                        .size(12.0)
                                        .color(meta_color),
                                );
                            } else {
                                ui.label(RichText::new(&m.content).size(13.5).color(content_color));
                            }
                        } else if m.msg_type == "chat.recommended"
                            && m.content.starts_with("[Cuộc gọi")
                        {
                            let clean_title = m
                                .content
                                .trim_start_matches('[')
                                .trim_end_matches(']')
                                .trim();
                            let is_miss = clean_title.to_lowercase().contains("nhỡ");
                            let is_video = clean_title.to_lowercase().contains("video");
                            let stripe_col = if is_miss { t.error_fg } else { t.accent };
                            let card_resp = Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_max_width(300.0_f32.min(inner_card_max_w));
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(clean_title)
                                                    .size(13.0)
                                                    .strong()
                                                    .color(if is_miss {
                                                        t.error_fg
                                                    } else {
                                                        content_color
                                                    }),
                                            );
                                            ui.label(
                                                RichText::new(if is_video {
                                                    "Cuộc gọi video Zalo"
                                                } else {
                                                    "Cuộc gọi thoại Zalo"
                                                })
                                                .size(11.0)
                                                .color(meta_color),
                                            );
                                        });
                                        ui.add_space(8.0);
                                        if paint_pill_button(
                                            ui,
                                            "Gọi lại",
                                            false,
                                            CornerRadius::same(9),
                                            &t,
                                        )
                                        .on_hover_text(if is_video {
                                            "Gọi lại video"
                                        } else {
                                            "Gọi lại thoại"
                                        })
                                        .clicked()
                                        {
                                            *pending_callback = Some(is_video);
                                        }
                                    });
                                });
                            let cr = card_resp.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(cr.min, Pos2::new(cr.left() + 3.0, cr.bottom())),
                                CornerRadius::same(1),
                                stripe_col,
                            );
                        } else if let Some(coords) =
                            extract_map_coords(&m.msg_type, &m.content, &m.file_url)
                        {
                            let map_card_resp = Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    let map_card_w = 276.0_f32.min(inner_card_max_w);
                                    let map_box_w = (map_card_w - 20.0).clamp(80.0, 256.0);
                                    ui.set_max_width(map_card_w);
                                    ui.label(
                                        RichText::new(format!("📍 {}", coords.label))
                                            .size(13.0)
                                            .strong()
                                            .color(content_color),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{:.5}, {:.5}",
                                            coords.lat, coords.lon
                                        ))
                                        .size(11.0)
                                        .color(meta_color),
                                    );
                                    ui.add_space(4.0);
                                    let (map_rect, map_resp) = ui.allocate_exact_size(
                                        Vec2::new(map_box_w, 160.0),
                                        Sense::click(),
                                    );
                                    let vc = map_rect.center();
                                    let (tx, ty, px, py) =
                                        lat_lon_to_tile_xy(coords.lat, coords.lon, 15);
                                    let base_min = Pos2::new(vc.x - px, vc.y - py);
                                    ui.painter().rect_filled(
                                        map_rect,
                                        CornerRadius::same(6),
                                        t.input_bg,
                                    );
                                    let clip_p = ui.painter().with_clip_rect(map_rect);
                                    let limit = 1i32 << 15;
                                    for dy in -1..=1 {
                                        let nty = ty + dy;
                                        if nty < 0 || nty >= limit {
                                            continue;
                                        }
                                        for dx in -1..=1 {
                                            let tile_rect = Rect::from_min_size(
                                                Pos2::new(
                                                    base_min.x + dx as f32 * 256.0,
                                                    base_min.y + dy as f32 * 256.0,
                                                ),
                                                Vec2::splat(256.0),
                                            );
                                            if !tile_rect.intersects(map_rect) {
                                                continue;
                                            }
                                            let url = osm_tile_url(15, tx + dx, nty);
                                            if let Some((tex, _)) = self.osm_textures.get(&url) {
                                                clip_p.image(
                                                    tex.id(),
                                                    tile_rect,
                                                    Rect::from_min_max(
                                                        Pos2::ZERO,
                                                        Pos2::new(1.0, 1.0),
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            } else if !self.failed_images.contains(&url) {
                                                to_fetch_media.push(url);
                                            }
                                        }
                                    }
                                    clip_p.circle_filled(
                                        vc,
                                        8.0,
                                        Color32::from_rgb(225, 45, 57),
                                    );
                                    clip_p.circle_stroke(
                                        vc,
                                        8.0,
                                        Stroke::new(2.0_f32, Color32::WHITE),
                                    );
                                    clip_p.circle_filled(vc, 2.5, Color32::WHITE);
                                    paint_osm_attribution_pill(&clip_p, map_rect, 9.5, &t);
                                    if map_resp.clicked() {
                                        *open_map = Some(coords.clone());
                                    } else {
                                        map_resp.on_hover_text("Nhấp để mở bản đồ tương tác");
                                    }
                                    ui.add_space(5.0);
                                    ui.horizontal(|ui| {
                                        if ui.small_button("Xem bản đồ").clicked() {
                                            *open_map = Some(coords.clone());
                                        }
                                        if ui.small_button("Google Maps").clicked() {
                                            self.open_external_url(&google_maps_url(
                                                coords.lat,
                                                coords.lon,
                                            ));
                                        }
                                        if ui.small_button("Chép tọa độ").clicked() {
                                            ctx.copy_text(format!(
                                                "{:.6}, {:.6}",
                                                coords.lat, coords.lon
                                            ));
                                        }
                                    });
                                });
                            let mr = map_card_resp.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(mr.min, Pos2::new(mr.left() + 3.0, mr.bottom())),
                                CornerRadius::same(1),
                                t.accent,
                            );
                        } else if let Some(card) = parse_link_card_view(m) {
                            if !card.caption.is_empty() {
                                self.render_rich_text_block(
                                    ctx,
                                    ui,
                                    &card.caption,
                                    13.5,
                                    content_color,
                                    link_color,
                                );
                                ui.add_space(5.0);
                            }

                            let link_key = if !m.msg_id.is_empty() {
                                m.msg_id.clone()
                            } else {
                                format!("{}:{}", m.timestamp_ms, card.url)
                            };
                            let is_expanded = self.expanded_links.contains(&link_key);
                            let card_resp = Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_max_width(420.0_f32.min(inner_card_max_w));
                                    let card_thumb = m.thumb_url.trim();
                                    if !card_thumb.is_empty() {
                                        if let Some((tex, sz)) =
                                            self.media_textures.get(card_thumb).cloned()
                                        {
                                            let max_w = 240.0_f32.min(inner_card_max_w);
                                            let scale = (max_w / sz.x.max(1.0)).min(1.0);
                                            let img_resp = ui.add(
                                                egui::Image::new((tex.id(), sz * scale))
                                                    .sense(Sense::click()),
                                            );
                                            if img_resp.clicked() {
                                                self.open_external_url(&card.url);
                                            }
                                            ui.add_space(4.0);
                                        }
                                    }
                                    if !card.domain.is_empty() {
                                        ui.label(
                                            RichText::new(card.domain.to_uppercase())
                                                .size(10.5)
                                                .strong()
                                                .color(link_color),
                                        );
                                    }
                                    let title_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new(&card.title)
                                                    .size(13.0)
                                                    .strong()
                                                    .color(content_color),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_text(&card.url);
                                    if title_resp.clicked() {
                                        self.open_external_url(&card.url);
                                    }
                                    if !card.desc.is_empty() {
                                        ui.add_space(2.0);
                                        let too_long = card.desc.chars().count() > 160;
                                        let shown_desc = if is_expanded || !too_long {
                                            card.desc.clone()
                                        } else {
                                            clamp_ui_text(&card.desc, 160)
                                        };
                                        self.render_rich_text_block(
                                            ctx,
                                            ui,
                                            &shown_desc,
                                            12.0,
                                            meta_color,
                                            link_color,
                                        );
                                        if too_long
                                            && ui
                                                .small_button(if is_expanded {
                                                    "Thu gọn"
                                                } else {
                                                    "Xem thêm"
                                                })
                                                .clicked()
                                        {
                                            if is_expanded {
                                                self.expanded_links.remove(&link_key);
                                                self.expanded_links_order.retain(|k| k != &link_key);
                                            } else {
                                                self.record_expanded_link(link_key.clone());
                                            }
                                        }
                                    }
                                    ui.add_space(3.0);
                                    render_right_action_row(
                                        ui,
                                        20.0,
                                        |ui| {
                                            if ui.small_button("Chép link").clicked() {
                                                ctx.copy_text(card.url.clone());
                                            }
                                        },
                                        |ui| {
                                            let short_u = clamp_ui_text(&card.url, 54);
                                            let url_resp = ui
                                                .add(
                                                    egui::Label::new(
                                                        RichText::new(short_u)
                                                            .size(11.0)
                                                            .color(link_color)
                                                            .underline(),
                                                    )
                                                    .truncate()
                                                    .sense(Sense::click()),
                                                )
                                                .on_hover_text(&card.url);
                                            if url_resp.clicked() {
                                                self.open_external_url(&card.url);
                                            }
                                        },
                                    );
                                });
                            let cr = card_resp.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(cr.min, Pos2::new(cr.left() + 3.0, cr.bottom())),
                                CornerRadius::same(1),
                                t.accent,
                            );
                        } else {
                            let is_photo_msg = is_photo_msg_type(&m.msg_type);
                            let is_vid_msg = is_video_msg_type(&m.msg_type);
                            let preview_u = if is_photo_msg {
                                best_preview_thumb_url_in_cache(
                                    m,
                                    &self.failed_images,
                                    Some(&self.media_textures),
                                )
                            } else {
                                let tu = m.thumb_url.trim();
                                if is_local_media_url(tu) && !self.media_textures.contains_key(tu) {
                                    ""
                                } else {
                                    tu
                                }
                            };
                            let mut hide_default_photo_label = false;
                            if !preview_u.is_empty() {
                                if let Some((tex, sz)) = self.media_textures.get(preview_u).cloned() {
                                    let max_w = 240.0_f32.min(inner_card_max_w);
                                    let scale = (max_w / sz.x.max(1.0)).min(1.0);
                                    let img_w = ui.add(
                                        egui::Image::new((tex.id(), sz * scale))
                                            .sense(if is_photo_msg {
                                                Sense::click()
                                            } else {
                                                Sense::hover()
                                            }),
                                    );
                                    if is_photo_msg && img_w.clicked() {
                                        *open_lightbox = Some((
                                            m.msg_id.clone(),
                                            m.thumb_url.clone(),
                                            m.file_url.clone(),
                                        ));
                                    } else if is_photo_msg {
                                        img_w.on_hover_text("Nhấp để xem ảnh phóng to ngay trong LVZ");
                                    }
                                    ui.add_space(4.0);
                                    if is_photo_msg && m.content == "[Hình ảnh]" {
                                        hide_default_photo_label = true;
                                    }
                                } else if self.failed_images.contains(preview_u) {
                                    let fail_reason = item_failure_reason(m, &self.failed_image_reasons);
                                    let retry_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new("[Không tải được ảnh xem trước — bấm thử lại]")
                                                    .size(11.5)
                                                    .color(meta_color),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_text(if let Some(r) = fail_reason {
                                            format!("{r} • Bấm để thử tải lại")
                                        } else {
                                            "Bấm để thử tải lại".to_string()
                                        });
                                    if retry_resp.clicked() {
                                        retry_media.push((
                                            m.thumb_url.clone(),
                                            m.file_url.clone(),
                                            is_vid_msg,
                                        ));
                                    }
                                } else if is_photo_msg {
                                    let loading_resp = ui
                                        .add(
                                            egui::Label::new(
                                                RichText::new("Đang tải ảnh... (bấm để xem)")
                                                    .size(11.5)
                                                    .color(meta_color),
                                            )
                                            .sense(Sense::click()),
                                        )
                                        .on_hover_text("Nhấp để mở trình xem ảnh phóng to");
                                    if loading_resp.clicked() {
                                        *open_lightbox = Some((
                                            m.msg_id.clone(),
                                            m.thumb_url.clone(),
                                            m.file_url.clone(),
                                        ));
                                    }
                                } else {
                                    ui.label(
                                        RichText::new("Đang tải ảnh...")
                                            .size(11.5)
                                            .color(meta_color),
                                    );
                                }
                            } else if is_safe_http_url(&m.thumb_url)
                                || (is_photo_msg && is_safe_http_url(&m.file_url))
                            {
                                let fail_reason = item_failure_reason(m, &self.failed_image_reasons);
                                let is_expired = fail_reason
                                    .is_some_and(|r| classify_image_failure(r) == ImageFailKind::Expired);
                                let label = if is_expired {
                                    "[Ảnh đã hết hạn trên máy chủ Zalo]"
                                } else {
                                    "[Lỗi tải ảnh — bấm thử lại]"
                                };
                                let retry_resp = ui
                                    .add(
                                        egui::Label::new(
                                            RichText::new(label).size(11.5).color(meta_color),
                                        )
                                        .sense(Sense::click()),
                                    )
                                    .on_hover_text(if let Some(r) = fail_reason {
                                        format!("{r} • Bấm để thử tải lại")
                                    } else {
                                        "Bấm để thử tải lại".to_string()
                                    });
                                if retry_resp.clicked() {
                                    retry_media.push((
                                        m.thumb_url.clone(),
                                        m.file_url.clone(),
                                        is_vid_msg,
                                    ));
                                }
                                if is_photo_msg && m.content == "[Hình ảnh]" {
                                    hide_default_photo_label = true;
                                }
                            } else if !m.thumb_url.trim().is_empty()
                                || (is_photo_msg && !m.file_url.trim().is_empty())
                            {
                                ui.label(
                                    RichText::new("[Không có liên kết ảnh hợp lệ]")
                                        .size(11.5)
                                        .color(meta_color),
                                );
                            }
                            if !hide_default_photo_label && !m.content.is_empty() {
                                self.render_rich_text_block(
                                    ctx,
                                    ui,
                                    &m.content,
                                    13.5,
                                    content_color,
                                    link_color,
                                );
                            }
                        }

                        if !m.file_url.trim().is_empty()
                            && !matches!(
                                m.msg_type.as_str(),
                                "chat.sticker" | "chat.recommended" | "chat.location.new"
                            )
                        {
                            let is_photo_msg = is_photo_msg_type(&m.msg_type);
                            if is_photo_msg {
                                let has_local_thumb = is_local_media_url(&m.thumb_url)
                                    && self.media_textures.contains_key(m.thumb_url.trim());
                                if (is_safe_http_url(&m.file_url) || has_local_thumb)
                                    && paint_ghost_chip(ui, "Xem ảnh", link_color, ghost_hover, 6)
                                        .on_hover_text("Mở trình xem ảnh nội bộ (phóng to, lưu PNG, chép ảnh)")
                                        .clicked()
                                {
                                    *open_lightbox = Some((
                                        m.msg_id.clone(),
                                        m.thumb_url.clone(),
                                        m.file_url.clone(),
                                    ));
                                }
                            } else {
                                let btn_label = if is_video_msg_type(&m.msg_type) {
                                    "Mở video"
                                } else {
                                    match m.msg_type.as_str() {
                                        "chat.voice" => "Nghe tin nhắn thoại",
                                        "chat.location.new" => "Mở bản đồ",
                                        _ => "Mở / Tải tệp",
                                    }
                                };
                                let is_file_chip = btn_label == "Mở / Tải tệp";
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 2.0);
                                    if is_safe_http_url(&m.file_url)
                                        && paint_ghost_chip(ui, btn_label, link_color, ghost_hover, 6)
                                            .on_hover_text(&m.file_url)
                                            .clicked()
                                    {
                                        if is_file_chip {
                                            self.trigger_attached_file_download(m);
                                        } else {
                                            self.open_external_url(&m.file_url);
                                        }
                                    }
                                    if is_file_chip && is_safe_http_url(&m.file_url) {
                                        if paint_ghost_chip(
                                            ui,
                                            "AI Tóm tắt",
                                            t.accent,
                                            ghost_hover,
                                            6,
                                        )
                                        .on_hover_text("Tải tệp và nhờ Trợ lý AI đọc tóm tắt")
                                        .clicked()
                                        {
                                            *pending_ai_file =
                                                Some((m.clone(), AiFileAction::Summarize));
                                        }
                                        if paint_ghost_chip(
                                            ui,
                                            "AI Dịch",
                                            t.accent,
                                            ghost_hover,
                                            6,
                                        )
                                        .on_hover_text("Tải tệp và nhờ Trợ lý AI dịch toàn bộ")
                                        .clicked()
                                        {
                                            *pending_ai_file =
                                                Some((m.clone(), AiFileAction::Translate));
                                        }
                                    }
                                });
                            }
                        }

                        let menu_id = if !m.msg_id.is_empty() {
                            m.msg_id.clone()
                        } else if !m.cli_msg_id.is_empty() {
                            m.cli_msg_id.clone()
                        } else {
                            format!("noid:{}:{}", m.timestamp_ms, m.sender_id)
                        };
                        let react_open =
                            self.open_reaction_menu_id.as_deref() == Some(menu_id.as_str());
                        let more_open =
                            self.open_more_menu_id.as_deref() == Some(menu_id.as_str());

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                            ui.label(
                                RichText::new(format_ts(m.timestamp_ms))
                                    .size(10.5)
                                    .color(meta_color),
                            );
                            if !m.reactions.is_empty() {
                                ui.add_space(4.0);
                                self.render_rich_text_line(
                                    ctx,
                                    ui,
                                    &m.reactions,
                                    RichTextStyle {
                                        font_size: 11.5,
                                        emoji_px: 14.0,
                                        text_color: meta_color,
                                        link_color,
                                    },
                                );
                            }
                            if m.msg_type != "chat.undo" {
                                if paint_ghost_chip(ui, "Trả lời", meta_color, ghost_hover, 6)
                                    .clicked()
                                {
                                    *pending_reply = Some(m.clone());
                                }
                                if paint_ghost_chip(ui, "Chép", meta_color, ghost_hover, 6)
                                    .on_hover_text("Sao chép nội dung tin nhắn")
                                    .clicked()
                                {
                                    let copy_val = if m.content.trim().is_empty() {
                                        m.file_url.clone()
                                    } else if !m.file_url.is_empty()
                                        && m.msg_type == "chat.recommended"
                                    {
                                        format!("{}\n{}", m.content, m.file_url)
                                    } else {
                                        m.content.clone()
                                    };
                                    ctx.copy_text(copy_val);
                                }
                                let heart_tex = self.get_or_render_emoji_tex(ctx, "❤️");
                                let like_tex = self.get_or_render_emoji_tex(ctx, "👍");
                                let heart_clicked = if let Some(ht) = heart_tex {
                                    let (hr, hresp) =
                                        ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                                    if hresp.hovered() {
                                        ui.painter().rect_filled(
                                            hr,
                                            CornerRadius::same(6),
                                            ghost_hover,
                                        );
                                    }
                                    ui.painter().image(
                                        ht.id(),
                                        hr.shrink(2.5),
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                    let clicked = hresp.clicked();
                                    hresp.on_hover_text("Thả tim");
                                    clicked
                                } else {
                                    paint_ghost_chip(ui, "♥", meta_color, ghost_hover, 6)
                                        .on_hover_text("Thả tim")
                                        .clicked()
                                };
                                if heart_clicked {
                                    *pending_reaction = Some((m.clone(), "/-heart", 5));
                                }
                                let like_clicked = if let Some(lt) = like_tex {
                                    let (lr, lresp) =
                                        ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
                                    if lresp.hovered() {
                                        ui.painter().rect_filled(
                                            lr,
                                            CornerRadius::same(6),
                                            ghost_hover,
                                        );
                                    }
                                    ui.painter().image(
                                        lt.id(),
                                        lr.shrink(2.5),
                                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                    let clicked = lresp.clicked();
                                    lresp.on_hover_text("Thích");
                                    clicked
                                } else {
                                    paint_ghost_chip(ui, "👍", meta_color, ghost_hover, 6)
                                        .on_hover_text("Thích")
                                        .clicked()
                                };
                                if like_clicked {
                                    *pending_reaction = Some((m.clone(), "/-strong", 3));
                                }
                                if paint_ghost_chip(
                                    ui,
                                    if react_open { "×" } else { "+" },
                                    meta_color,
                                    ghost_hover,
                                    6,
                                )
                                .on_hover_text("Chọn đủ 6 biểu cảm Zalo")
                                .clicked()
                                {
                                    if react_open {
                                        self.open_reaction_menu_id = None;
                                    } else {
                                        self.open_reaction_menu_id = Some(menu_id.clone());
                                        self.open_more_menu_id = None;
                                    }
                                }
                                if paint_ghost_chip(
                                    ui,
                                    if more_open { "▴" } else { "⋯" },
                                    if more_open { link_color } else { meta_color },
                                    ghost_hover,
                                    6,
                                )
                                .on_hover_text("Chuyển tiếp, thu hồi & xóa tin nhắn")
                                .clicked()
                                {
                                    if more_open {
                                        self.open_more_menu_id = None;
                                    } else {
                                        self.open_more_menu_id = Some(menu_id.clone());
                                        self.open_reaction_menu_id = None;
                                    }
                                }
                            }
                        });

                        if react_open {
                            ui.add_space(3.0);
                            Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        for &(r_icon, r_type, glyph, tip) in ALL_ZALO_REACTIONS {
                                            let clicked = if let Some(rt) =
                                                self.get_or_render_emoji_tex(ctx, glyph)
                                            {
                                                ui.add(egui::Button::image((
                                                    rt.id(),
                                                    Vec2::splat(16.0),
                                                )))
                                                .on_hover_text(tip)
                                                .clicked()
                                            } else {
                                                ui.small_button(glyph).on_hover_text(tip).clicked()
                                            };
                                            if clicked {
                                                *pending_reaction =
                                                    Some((m.clone(), r_icon, r_type));
                                                self.open_reaction_menu_id = None;
                                            }
                                        }
                                    });
                                });
                        }
                        if more_open && m.msg_type != "chat.undo" {
                            ui.add_space(3.0);
                            Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::symmetric(6, 3))
                                .show(ui, |ui| {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                                        if paint_ghost_chip(
                                            ui,
                                            "Chuyển tiếp",
                                            t.text_primary,
                                            t.sidebar_item_hover,
                                            6,
                                        )
                                        .on_hover_text("Chuyển tiếp tin nhắn này tới hội thoại khác")
                                        .clicked()
                                        {
                                            *pending_forward = Some(m.clone());
                                            self.open_more_menu_id = None;
                                        }
                                        if m.is_self
                                            && !m.msg_id.starts_with("local-")
                                            && paint_ghost_chip(
                                                ui,
                                                "Thu hồi",
                                                t.text_primary,
                                                t.sidebar_item_hover,
                                                6,
                                            )
                                            .clicked()
                                        {
                                            *pending_undo = Some(m.clone());
                                            self.open_more_menu_id = None;
                                        }
                                        if paint_ghost_chip(
                                            ui,
                                            "Hỏi / Dịch AI",
                                            t.accent,
                                            t.sidebar_item_hover,
                                            6,
                                        )
                                        .on_hover_text("Đưa nội dung tin nhắn sang Trợ lý AI để hỏi hoặc dịch")
                                        .clicked()
                                        {
                                            *pending_ai_prompt = Some(m.clone());
                                            self.open_more_menu_id = None;
                                        }
                                        if !m.msg_id.starts_with("local-")
                                            && paint_ghost_chip(
                                                ui,
                                                "Xóa",
                                                t.error_fg,
                                                t.sidebar_item_hover,
                                                6,
                                            )
                                            .on_hover_text("Xóa tin nhắn này chỉ ở phía bạn")
                                            .clicked()
                                        {
                                            *pending_delete = Some(m.clone());
                                            self.open_more_menu_id = None;
                                        }
                                    });
                                });
                        }
                    });
                });
            let bubble_rect = frame_resp.response.rect;
            if m.is_self && t.has_gradients {
                paint_gradient_card_bg(
                    ui.painter(),
                    bg_slot,
                    bubble_rect,
                    bubble_cr,
                    &t.self_bubble_stops(),
                    GradientAxis::Diagonal,
                    Some(frame_stroke),
                    Some((t.shadow_color, 10, [0, 2])),
                );
            } else {
                paint_elevated_card_bg(
                    ui.painter(),
                    bg_slot,
                    bubble_rect,
                    bubble_cr,
                    bubble_bg,
                    frame_stroke,
                    Some((t.shadow_color, 10, [0, 2])),
                );
            }
            bubble_rect
        });
        ui.add_space(6.0);
        outer.inner
    }

    fn render_conv_info_panel(&mut self, ctx: &egui::Context, t: ThemeSpec) {
        let Some(conv) = self
            .selected_conv_id
            .as_ref()
            .and_then(|id| self.conversations.iter().find(|c| &c.id == id))
            .cloned()
        else {
            self.show_info_panel = false;
            return;
        };

        if !conv.is_group && self.info_tab == ConvInfoTab::Members {
            self.info_tab = ConvInfoTab::PhotoVideo;
        }

        let mut close_panel = false;
        let mut queue_avatars: Vec<String> = Vec::new();
        let mut queue_media: Vec<String> = Vec::new();
        let mut retry_media: Vec<(String, String, bool)> = Vec::new();
        let mut open_lightbox_items: Option<(Arc<Vec<ChatMessage>>, String, String, String)> = None;
        let mut open_external: Option<String> = None;
        let mut pending_file_download: Option<ChatMessage> = None;
        let mut open_map_coords: Option<MapCoords> = None;
        let mut jump_target: Option<(String, String, i64)> = None;
        let mut sync_current_tab = false;
        let mut open_dm_user: Option<(String, String, String)> = None;

        let screen_w = ctx.screen_rect().width();
        let (min_w, def_w, max_w) = if screen_w < 880.0 {
            let max_info = (screen_w - 64.0 - 230.0 - 260.0).clamp(190.0, 260.0);
            (180.0_f32, 220.0_f32.min(max_info), max_info)
        } else {
            let max_info = (screen_w - 64.0 - 240.0 - 270.0).clamp(260.0, 380.0);
            (260.0_f32, 300.0_f32.min(max_info), max_info)
        };

        egui::SidePanel::right("zalo-conv-info")
            .default_width(def_w)
            .width_range(min_w..=max_w)
            .resizable(true)
            .show_separator_line(false)
            .frame(Frame::new().fill(t.sidebar_bg).inner_margin(Margin::same(10)))
            .show(ctx, |ui| {
                let panel_r = ui.max_rect();
                ui.painter().line_segment(
                    [
                        Pos2::new(panel_r.left() + 0.5, panel_r.top()),
                        Pos2::new(panel_r.left() + 0.5, panel_r.bottom()),
                    ],
                    Stroke::new(1.0_f32, t.border),
                );
                let _ = render_right_action_row(
                    ui,
                    26.0,
                    |ui| {
                        if paint_pill_button(ui, "×", false, CornerRadius::same(9), &t)
                            .on_hover_text("Đóng (Ctrl+I)")
                            .clicked()
                        {
                            close_panel = true;
                        }
                    },
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Thông tin hội thoại")
                                    .size(14.5)
                                    .strong()
                                    .color(t.text_primary),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.add_space(8.0);

                let sum_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 12 });
                let sum_slot = ui.painter().add(Shape::Noop);
                let sum_resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(sum_cr)
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            render_avatar_with_cache(
                                ui,
                                &self.avatar_textures,
                                &conv.avatar_url,
                                &conv.name,
                                conv.is_group,
                                40.0,
                                None,
                            );
                            ui.vertical(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&conv.name)
                                            .size(14.0)
                                            .strong()
                                            .color(t.text_primary),
                                    )
                                    .truncate(),
                                );
                                ui.label(
                                    RichText::new(if conv.is_group {
                                        format!("Nhóm • {}", conv.peer_id)
                                    } else {
                                        format!("1-1 • {}", conv.peer_id)
                                    })
                                    .size(11.0)
                                    .color(t.text_muted),
                                );
                            });
                        });
                        ui.add_space(8.0);
                        let act_r = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 9 });
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::splat(5.0);
                            if paint_pill_button(
                                ui,
                                if conv.is_pinned { "Bỏ ghim" } else { "Ghim" },
                                conv.is_pinned,
                                act_r,
                                &t,
                            )
                            .clicked()
                            {
                                let _ = self.worker.tx.send(UiCommand::TogglePinConversation {
                                    conv_id: conv.id.clone(),
                                    peer_id: conv.peer_id.clone(),
                                    is_group: conv.is_group,
                                    pin: !conv.is_pinned,
                                });
                            }
                            let conv_muted = self.notification_settings.is_conv_muted(&conv.id);
                            if paint_pill_button(
                                ui,
                                if conv_muted { "Bật TB" } else { "Tắt TB" },
                                conv_muted,
                                act_r,
                                &t,
                            )
                            .on_hover_text(if conv_muted {
                                "Thông báo tin nhắn hội thoại này đang TẮT — bấm để bật lại"
                            } else {
                                "Bấm để tắt thông báo tin nhắn của riêng hội thoại này"
                            })
                            .clicked()
                            {
                                self.notification_settings.toggle_conv_muted(&conv.id);
                                self.save_notification_settings();
                            }
                            if paint_pill_button(
                                ui,
                                if conv.unread_count > 0 {
                                    "Đã đọc"
                                } else {
                                    "Chưa đọc"
                                },
                                conv.unread_count > 0,
                                act_r,
                                &t,
                            )
                            .clicked()
                            {
                                let _ = self.worker.tx.send(UiCommand::ToggleMarkUnread {
                                    conv_id: conv.id.clone(),
                                    peer_id: conv.peer_id.clone(),
                                    is_group: conv.is_group,
                                    mark_unread: conv.unread_count == 0,
                                });
                            }
                            if paint_pill_button(ui, "Tìm tin", false, act_r, &t).clicked() {
                                self.open_chat_search();
                            }
                            if paint_pill_button(ui, "Đồng bộ kho", false, act_r, &t).clicked() {
                                sync_current_tab = true;
                            }
                        });
                    });
                paint_elevated_card_bg(
                    ui.painter(),
                    sum_slot,
                    sum_resp.response.rect,
                    sum_cr,
                    t.card_bg,
                    Stroke::new(1.0_f32, t.border),
                    Some((t.shadow_color, 10, [0, 2])),
                );
                ui.add_space(8.0);

                let prev_tab = self.info_tab;
                let tab_r = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 9 });
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(4.0);
                    let tabs: &[(ConvInfoTab, &str)] = if conv.is_group {
                        &[
                            (ConvInfoTab::PhotoVideo, "Ảnh/Video"),
                            (ConvInfoTab::File, "File"),
                            (ConvInfoTab::Link, "Link"),
                            (ConvInfoTab::Location, "Vị trí"),
                            (ConvInfoTab::Members, "Thành viên"),
                        ]
                    } else {
                        &[
                            (ConvInfoTab::PhotoVideo, "Ảnh/Video"),
                            (ConvInfoTab::File, "File"),
                            (ConvInfoTab::Link, "Link"),
                            (ConvInfoTab::Location, "Vị trí"),
                        ]
                    };
                    for &(tab_val, label) in tabs {
                        if paint_pill_button(ui, label, self.info_tab == tab_val, tab_r, &t)
                            .clicked()
                        {
                            self.info_tab = tab_val;
                        }
                    }
                });
                if self.info_tab != prev_tab {
                    self.load_active_info_tab(&conv, false);
                }
                ui.add_space(8.0);

                match self.info_tab {
                    ConvInfoTab::Members => {
                        let is_loading = self.group_members_loading.contains(&conv.id);
                        let _ = render_right_action_row(
                            ui,
                            26.0,
                            |ui| {
                                if paint_pill_button(
                                    ui,
                                    "Tải lại",
                                    false,
                                    CornerRadius::same(9),
                                    &t,
                                )
                                .clicked()
                                {
                                    sync_current_tab = true;
                                }
                            },
                            |ui| {
                                let w = ui.available_width().max(60.0);
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.group_member_filter)
                                        .id(egui::Id::new("lvz_group_member_filter_input"))
                                        .hint_text("Lọc thành viên...")
                                        .interactive(self.lightbox.is_none())
                                        .desired_width(w),
                                );
                            },
                        );
                        if let Some(err) = self.group_members_error.get(&conv.id) {
                            ui.add_space(4.0);
                            ui.label(RichText::new(err).size(11.0).color(t.error_fg));
                            if !is_loading
                                && paint_pill_button(
                                    ui,
                                    "Thử tải lại",
                                    false,
                                    CornerRadius::same(9),
                                    &t,
                                )
                                .clicked()
                            {
                                sync_current_tab = true;
                            }
                        }
                        if is_loading {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("Đang tải danh sách thành viên...").size(12.0));
                            });
                        }
                        let (total_count, members) = self
                            .group_members_cache
                            .get(&conv.id)
                            .map(|(c, m)| (*c, Arc::clone(m)))
                            .unwrap_or_default();
                        if total_count > 0 {
                            ui.label(
                                RichText::new(format!("Tổng: {total_count} thành viên"))
                                    .size(11.5)
                                    .color(t.text_muted),
                            );
                        }
                        let mf = self.group_member_filter.trim().to_lowercase();
                        ScrollArea::vertical()
                            .id_salt(("info-members-scroll", &conv.id))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for m in members.iter().filter(|m| {
                                    mf.is_empty()
                                        || m.name.to_lowercase().contains(&mf)
                                        || m.uid.to_lowercase().contains(&mf)
                                }) {
                                    let av_u = m.avatar_url.trim();
                                    if !av_u.is_empty()
                                        && is_safe_http_url(av_u)
                                        && !self.avatar_textures.contains_key(av_u)
                                        && !self.failed_images.contains(av_u)
                                    {
                                        queue_avatars.push(av_u.to_string());
                                    }
                                    ui.horizontal(|ui| {
                                        render_avatar_with_cache(
                                            ui,
                                            &self.avatar_textures,
                                            &m.avatar_url,
                                            &m.name,
                                            false,
                                            28.0,
                                            None,
                                        );
                                        ui.vertical(|ui| {
                                            ui.set_max_width((ui.available_width() - 68.0).max(80.0));
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&m.name)
                                                        .size(12.5)
                                                        .color(t.text_primary),
                                                )
                                                .truncate(),
                                            );
                                            if !m.role.is_empty() {
                                                ui.label(
                                                    RichText::new(&m.role)
                                                        .size(10.5)
                                                        .color(t.accent),
                                                );
                                            }
                                        });
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if m.uid != self.logged_uid
                                                && !m.uid.is_empty()
                                                && paint_pill_button(
                                                    ui,
                                                    "Nhắn",
                                                    false,
                                                    CornerRadius::same(8),
                                                    &t,
                                                )
                                                .clicked()
                                            {
                                                open_dm_user = Some((
                                                    m.uid.clone(),
                                                    m.name.clone(),
                                                    m.avatar_url.clone(),
                                                ));
                                            }
                                        });
                                    });
                                    ui.add_space(4.0);
                                }
                            });
                    }
                    _ => {
                        let kind = match self.info_tab {
                            ConvInfoTab::PhotoVideo => ConvMediaKind::PhotoVideo,
                            ConvInfoTab::File => ConvMediaKind::File,
                            ConvInfoTab::Link => ConvMediaKind::Link,
                            ConvInfoTab::Location | ConvInfoTab::Members => ConvMediaKind::Location,
                        };
                        let key = (conv.id.clone(), kind);
                        let is_loading = self.conv_media_loading.contains(&key);
                        if is_loading {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("Đang tải dữ liệu...").size(12.0));
                            });
                        }
                        if let Some(note) = self.conv_media_notes.get(&key) {
                            ui.label(RichText::new(note).size(11.0).color(t.text_muted));
                        }
                        let items = self
                            .conv_media_cache
                            .get(&key)
                            .cloned()
                            .unwrap_or_default();

                        ScrollArea::vertical()
                            .id_salt(("info-media-scroll", &conv.id, kind))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if items.is_empty() && !is_loading {
                                    ui.add_space(16.0);
                                    ui.label(
                                        RichText::new("Chưa có dữ liệu cục bộ. Bấm 'Đồng bộ kho' để tải thêm từ máy chủ.")
                                            .size(12.0)
                                            .color(t.text_muted),
                                    );
                                    return;
                                }

                                if kind == ConvMediaKind::PhotoVideo {
                                    let thumb_sz = ((ui.available_width() - 16.0) / 3.0).clamp(52.0, 92.0);
                                    for chunk in items.chunks(3) {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::splat(5.0);
                                            for item in chunk {
                                                let (rect, resp) = ui.allocate_exact_size(
                                                    Vec2::splat(thumb_sz),
                                                    Sense::click(),
                                                );
                                                paint_media_thumb_box(
                                                    ui,
                                                    rect,
                                                    item,
                                                    false,
                                                    &self.media_textures,
                                                    &self.failed_images,
                                                    &self.failed_image_reasons,
                                                    &t,
                                                    &mut queue_media,
                                                );
                                                let thumb_u = best_preview_thumb_url_in_cache(
                                                    item,
                                                    &self.failed_images,
                                                    Some(&self.media_textures),
                                                );
                                                let is_vid = is_video_msg_type(&item.msg_type);
                                                let has_any_http = is_safe_http_url(&item.thumb_url)
                                                    || is_safe_http_url(&item.file_url);
                                                let vid_thumb_failed =
                                                    is_vid && thumb_u.is_empty() && has_any_http;
                                                let is_failed =
                                                    !is_vid && thumb_u.is_empty() && has_any_http;
                                                let is_unusable =
                                                    !is_vid && thumb_u.is_empty() && !has_any_http;
                                                let fail_reason = if is_failed || vid_thumb_failed {
                                                    item_failure_reason(item, &self.failed_image_reasons)
                                                } else {
                                                    None
                                                };
                                                let is_expired = fail_reason.is_some_and(|r| {
                                                    classify_image_failure(r) == ImageFailKind::Expired
                                                });
                                                let mut ctx_open = false;
                                                let mut ctx_retry = false;
                                                let mut ctx_jump = false;
                                                resp.context_menu(|ui| {
                                                    if is_failed {
                                                        if ui.button("Thử tải lại ảnh").clicked() {
                                                            ctx_retry = true;
                                                            ui.close_menu();
                                                        }
                                                    } else if is_vid {
                                                        if ui.button("Mở video").clicked() {
                                                            ctx_open = true;
                                                            ui.close_menu();
                                                        }
                                                        if vid_thumb_failed
                                                            && ui
                                                                .button("Thử tải lại ảnh xem trước")
                                                                .clicked()
                                                        {
                                                            ctx_retry = true;
                                                            ui.close_menu();
                                                        }
                                                    } else if !is_unusable
                                                        && ui.button("Xem ảnh phóng to").clicked()
                                                    {
                                                        ctx_open = true;
                                                        ui.close_menu();
                                                    }
                                                    if !item.msg_id.is_empty()
                                                        && !item.msg_id.starts_with("cloud-")
                                                        && ui.button("Nhảy tới tin nhắn").clicked()
                                                    {
                                                        ctx_jump = true;
                                                        ui.close_menu();
                                                    }
                                                });
                                                if ctx_retry || (resp.clicked() && is_failed) {
                                                    retry_media.push((
                                                        item.thumb_url.clone(),
                                                        item.file_url.clone(),
                                                        is_vid,
                                                    ));
                                                } else if resp.clicked() || ctx_open {
                                                    if is_vid {
                                                        let u = if is_safe_http_url(&item.file_url) {
                                                            item.file_url.as_str()
                                                        } else if is_safe_http_url(&item.thumb_url) {
                                                            item.thumb_url.as_str()
                                                        } else {
                                                            ""
                                                        };
                                                        if vid_thumb_failed && u.is_empty() {
                                                            retry_media.push((
                                                                item.thumb_url.clone(),
                                                                item.file_url.clone(),
                                                                true,
                                                            ));
                                                        } else if !u.is_empty() {
                                                            open_external = Some(u.to_string());
                                                        }
                                                    } else if !is_unusable {
                                                        open_lightbox_items = Some((
                                                            Arc::clone(&items),
                                                            item.msg_id.clone(),
                                                            item.thumb_url.clone(),
                                                            item.file_url.clone(),
                                                        ));
                                                    }
                                                } else if ctx_jump {
                                                    jump_target = Some((
                                                        conv.id.clone(),
                                                        item.msg_id.clone(),
                                                        item.timestamp_ms,
                                                    ));
                                                } else if is_failed || is_unusable {
                                                    let tip = if is_expired {
                                                        format!(
                                                            "{} • Ảnh đã hết hạn trên máy chủ Zalo (HTTP 404) và chưa được lưu đệm cục bộ • Nhấp để thử lại",
                                                            format_search_ts(item.timestamp_ms)
                                                        )
                                                    } else if let Some(r) = fail_reason {
                                                        format!(
                                                            "{} • Lỗi tải ảnh: {r} • Nhấp để thử tải lại",
                                                            format_search_ts(item.timestamp_ms)
                                                        )
                                                    } else if is_failed {
                                                        format!(
                                                            "{} • Chưa tải được ảnh • Nhấp để thử tải lại",
                                                            format_search_ts(item.timestamp_ms)
                                                        )
                                                    } else {
                                                        format!(
                                                            "{} • Không có đường dẫn ảnh hợp lệ",
                                                            format_search_ts(item.timestamp_ms)
                                                        )
                                                    };
                                                    resp.on_hover_text(tip);
                                                } else if vid_thumb_failed {
                                                    resp.on_hover_text(format!(
                                                        "{} • Lỗi tải ảnh xem trước video (chuột phải để thử tải lại) • {}",
                                                        format_search_ts(item.timestamp_ms),
                                                        item.content
                                                    ));
                                                } else {
                                                    resp.on_hover_text(format!(
                                                        "{} • {}",
                                                        format_search_ts(item.timestamp_ms),
                                                        item.content
                                                    ));
                                                }
                                            }
                                        });
                                        ui.add_space(5.0);
                                    }
                                } else {
                                    for item in items.iter() {
                                        let item_cr = CornerRadius::same(if t.widget_radius <= 4 {
                                            4
                                        } else {
                                            10
                                        });
                                        Frame::new()
                                            .fill(t.card_bg)
                                            .stroke(Stroke::new(1.0_f32, t.border))
                                            .corner_radius(item_cr)
                                            .inner_margin(Margin::symmetric(10, 7))
                                            .show(ui, |ui| {
                                                let title = match kind {
                                                    ConvMediaKind::Link => {
                                                        if let Some(card) = parse_link_card_view(item) {
                                                            if !card.title.is_empty() {
                                                                card.title
                                                            } else {
                                                                card.url
                                                            }
                                                        } else {
                                                            item.content.clone()
                                                        }
                                                    }
                                                    ConvMediaKind::Location => {
                                                        if let Some(c) = extract_map_coords(
                                                            &item.msg_type,
                                                            &item.content,
                                                            &item.file_url,
                                                        ) {
                                                            format!(
                                                                "{} ({:.4}, {:.4})",
                                                                c.label, c.lat, c.lon
                                                            )
                                                        } else {
                                                            item.content.clone()
                                                        }
                                                    }
                                                    _ => item.content.clone(),
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(clamp_ui_text(&title, 70))
                                                            .size(12.0)
                                                            .strong()
                                                            .color(t.text_primary),
                                                    )
                                                    .wrap(),
                                                );
                                                ui.label(
                                                    RichText::new(format_ts(item.timestamp_ms))
                                                        .size(10.5)
                                                        .color(t.text_muted),
                                                );
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 4.0;
                                                    if kind == ConvMediaKind::Location {
                                                        if let Some(c) = extract_map_coords(
                                                            &item.msg_type,
                                                            &item.content,
                                                            &item.file_url,
                                                        ) {
                                                            if paint_ghost_chip(
                                                                ui,
                                                                "Xem bản đồ",
                                                                t.accent,
                                                                t.sidebar_item_hover,
                                                                6,
                                                            )
                                                            .clicked()
                                                            {
                                                                open_map_coords = Some(c);
                                                            }
                                                        }
                                                    } else if is_safe_http_url(&item.file_url)
                                                        && paint_ghost_chip(
                                                            ui,
                                                            if kind == ConvMediaKind::File {
                                                                "Mở / Tải tệp"
                                                            } else {
                                                                "Mở"
                                                            },
                                                            t.accent,
                                                            t.sidebar_item_hover,
                                                            6,
                                                        )
                                                        .clicked()
                                                    {
                                                        if kind == ConvMediaKind::File {
                                                            pending_file_download = Some(item.clone());
                                                        } else {
                                                            open_external = Some(item.file_url.clone());
                                                        }
                                                    }
                                                    if kind == ConvMediaKind::Link
                                                        && !item.file_url.is_empty()
                                                        && paint_ghost_chip(
                                                            ui,
                                                            "Chép",
                                                            t.text_muted,
                                                            t.sidebar_item_hover,
                                                            6,
                                                        )
                                                        .clicked()
                                                    {
                                                        ctx.copy_text(item.file_url.clone());
                                                    }
                                                    if !item.msg_id.is_empty()
                                                        && !item.msg_id.starts_with("cloud-")
                                                        && paint_ghost_chip(
                                                            ui,
                                                            "Nhảy tới tin",
                                                            t.accent,
                                                            t.sidebar_item_hover,
                                                            6,
                                                        )
                                                        .clicked()
                                                    {
                                                        jump_target = Some((
                                                            conv.id.clone(),
                                                            item.msg_id.clone(),
                                                            item.timestamp_ms,
                                                        ));
                                                    }
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }
                                }
                            });
                    }
                }
            });

        for u in queue_avatars {
            self.request_image_once(&u, true);
        }
        for u in queue_media {
            self.request_image_once(&u, false);
        }
        for (tu, fu, is_vid) in retry_media {
            self.retry_failed_media(&tu, &fu, is_vid);
        }
        if close_panel {
            self.show_info_panel = false;
        }
        if sync_current_tab {
            self.load_active_info_tab(&conv, true);
        }
        if let Some(u) = open_external {
            self.open_external_url(&u);
        }
        if let Some(item) = pending_file_download {
            self.trigger_attached_file_download(&item);
        }
        if let Some((items, msg_id, thumb_u, file_u)) = open_lightbox_items {
            self.open_image_lightbox(&items, &msg_id, &thumb_u, &file_u);
        }
        if let Some(c) = open_map_coords {
            self.open_map_viewer(c);
        }
        if let Some((cid, mid, ts)) = jump_target {
            self.jump_to_message(cid, mid, ts);
        }
        if let Some((uid, display_name, avatar_url)) = open_dm_user {
            let canon = canonical_conv_id(&uid, false);
            if !canon.is_empty() {
                let _ = self.worker.tx.send(UiCommand::OpenDirectChatWithUser {
                    uid: canon.clone(),
                    display_name,
                    avatar_url,
                });
                self.switch_conversation(canon);
            }
        }
    }

    fn render_global_search_modal(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();
        let mut open = self.show_global_search;
        let mut trigger_search_now = false;
        let mut schedule_search_debounce = false;
        let mut lookup_phone = false;
        let mut jump_hit: Option<SearchHit> = None;
        let mut open_lightbox_global: Option<(String, String, String, String)> = None;
        let mut open_external: Option<String> = None;
        let mut queue_media: Vec<String> = Vec::new();
        let mut retry_media: Vec<(String, String, bool)> = Vec::new();
        let mut open_conv_id: Option<String> = None;
        let mut open_dm: Option<PhoneLookupUser> = None;
        let max_sz = modal_inner_max_size(ctx, Vec2::new(280.0, 200.0));
        let def_sz = Vec2::new(680.0, 520.0).min(max_sz);

        egui::Window::new("Tìm kiếm chung & tra số điện thoại")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(def_sz)
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let mut trigger_search_btn = false;
                let mut trigger_search_input = false;
                let _ = render_right_action_row(
                    ui,
                    30.0,
                    |ui| {
                        if paint_pill_button(ui, "Tìm", false, CornerRadius::same(12), &t).clicked()
                        {
                            trigger_search_btn = true;
                        }
                    },
                    |ui| {
                        let pill_w = ui.available_width().max(100.0);
                        Frame::new()
                            .fill(t.input_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                let te = ui.add(
                                    egui::TextEdit::singleline(&mut self.global_search_query)
                                        .id(egui::Id::new("lvz_global_search_input"))
                                        .frame(false)
                                        .hint_text("Tìm hội thoại, tin nhắn, file, link trên toàn bộ lịch sử...")
                                        .interactive(self.lightbox.is_none())
                                        .desired_width((pill_w - 22.0).max(70.0)),
                                );
                                if self.global_search_focus_once {
                                    self.global_search_focus_once = false;
                                    te.request_focus();
                                }
                                if (te.has_focus() || te.lost_focus())
                                    && ctx.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    trigger_search_input = true;
                                    te.request_focus();
                                } else if te.changed() {
                                    let allow_empty = matches!(
                                        self.global_search_scope,
                                        GlobalSearchScope::Media
                                            | GlobalSearchScope::Files
                                            | GlobalSearchScope::Links
                                    );
                                    if self.global_search_query.trim().is_empty() && !allow_empty {
                                        trigger_search_input = true;
                                    } else {
                                        schedule_search_debounce = true;
                                    }
                                }
                            });
                    },
                );
                if trigger_search_btn || trigger_search_input {
                    trigger_search_now = true;
                }
                ui.add_space(8.0);
                let prev_scope = self.global_search_scope;
                paint_segmented_tabs(
                    ui,
                    &mut self.global_search_scope,
                    &[
                        (GlobalSearchScope::All, "Tất cả"),
                        (GlobalSearchScope::Conversations, "Hội thoại"),
                        (GlobalSearchScope::Messages, "Tin nhắn"),
                        (GlobalSearchScope::Media, "Ảnh/Video"),
                        (GlobalSearchScope::Files, "File"),
                        (GlobalSearchScope::Links, "Link"),
                    ],
                    false,
                    &t,
                );
                if self.global_search_scope != prev_scope {
                    trigger_search_now = true;
                }
                ui.add_space(8.0);
                let phone_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 12 });
                let phone_slot = ui.painter().add(Shape::Noop);
                let phone_resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(phone_cr)
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        let phone_input_w = (ui.available_width() - 220.0).clamp(110.0, 175.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Tìm bạn qua SĐT:")
                                    .size(12.0)
                                    .strong()
                                    .color(t.text_primary),
                            );
                            Frame::new()
                                .fill(t.input_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(8, 4))
                                .show(ui, |ui| {
                                    let pe = ui.add(
                                        egui::TextEdit::singleline(&mut self.phone_lookup_input)
                                            .id(egui::Id::new("lvz_phone_lookup_input"))
                                            .frame(false)
                                            .hint_text("Ví dụ: 0912345678 hoặc +84...")
                                            .interactive(self.lightbox.is_none())
                                            .desired_width(phone_input_w),
                                    );
                                    if pe.has_focus()
                                        && ctx.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        lookup_phone = true;
                                    }
                                });
                            if paint_pill_button(ui, "Tra SĐT", false, CornerRadius::same(10), &t)
                                .clicked()
                            {
                                lookup_phone = true;
                            }
                            if self.phone_lookup_loading {
                                ui.spinner();
                            }
                        });
                        if let Some(err) = &self.phone_lookup_error {
                            ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                        }
                        if let Some(u) = &self.phone_lookup_result {
                            ui.add_space(6.0);
                            let _ = render_right_action_row(
                                ui,
                                44.0,
                                |ui| {
                                    if paint_gradient_cta_button(
                                        ui,
                                        "Nhắn tin ngay",
                                        Vec2::new(114.0, 28.0),
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        open_dm = Some(u.clone());
                                    }
                                },
                                |ui| {
                                    render_avatar_with_cache(
                                        ui,
                                        &self.avatar_textures,
                                        &u.avatar_url,
                                        &u.display_name,
                                        false,
                                        34.0,
                                        None,
                                    );
                                    let txt_w = ui.available_width().max(40.0);
                                    ui.vertical(|ui| {
                                        ui.set_max_width(txt_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&u.display_name)
                                                    .size(13.0)
                                                    .strong()
                                                    .color(t.text_primary),
                                            )
                                            .truncate(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("{} • UID {}", u.phone, u.uid))
                                                    .size(11.0)
                                                    .color(t.text_muted),
                                            )
                                            .truncate(),
                                        );
                                        if !u.status.is_empty() {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(clamp_ui_text(&u.status, 65))
                                                        .size(11.0)
                                                        .color(t.text_muted),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                },
                            );
                        }
                    });
                paint_elevated_card_bg(
                    ui.painter(),
                    phone_slot,
                    phone_resp.response.rect,
                    phone_cr,
                    t.card_bg,
                    Stroke::new(1.0_f32, t.border),
                    Some((t.shadow_color, 8, [0, 2])),
                );

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);

                if self.global_search_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Đang tìm trong SQLite...").size(12.0));
                    });
                }

                ScrollArea::vertical()
                    .id_salt("global-search-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let allow_empty = matches!(
                            self.global_search_scope,
                            GlobalSearchScope::Media
                                | GlobalSearchScope::Files
                                | GlobalSearchScope::Links
                        );
                        if self.global_search_query.trim().is_empty() && !allow_empty {
                            ui.label(
                                RichText::new("Nhập từ khóa để tìm trên toàn bộ tin nhắn, tên hội thoại, ảnh/video, file và link.")
                                    .size(12.5)
                                    .color(t.text_muted),
                            );
                            return;
                        }
                        if self.global_search_convs.is_empty()
                            && self.global_search_hits.is_empty()
                            && !self.global_search_loading
                        {
                            ui.label(
                                RichText::new("Không tìm thấy kết quả phù hợp.")
                                    .size(12.5)
                                    .color(t.text_muted),
                            );
                            return;
                        }
                        for c in &self.global_search_convs {
                            let res_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 10 });
                            Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(res_cr)
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    let _ = render_right_action_row(
                                        ui,
                                        26.0,
                                        |ui| {
                                            if paint_pill_button(
                                                ui,
                                                "Mở chat",
                                                false,
                                                CornerRadius::same(9),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                open_conv_id = Some(c.id.clone());
                                            }
                                        },
                                        |ui| {
                                            let left_w = ui.available_width().max(60.0);
                                            let tag = if c.is_group {
                                                "[Hội thoại nhóm]"
                                            } else {
                                                "[Hội thoại 1-1]"
                                            };
                                            let name_max = (left_w - 108.0).max(40.0);
                                            ui.scope(|ui| {
                                                ui.set_max_width(name_max);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&c.name)
                                                            .size(13.0)
                                                            .strong()
                                                            .color(t.text_primary),
                                                    )
                                                    .truncate(),
                                                );
                                            });
                                            ui.label(
                                                RichText::new(tag)
                                                    .size(11.0)
                                                    .color(t.text_muted),
                                            );
                                        },
                                    );
                                });
                            ui.add_space(4.0);
                        }
                        if self.global_search_scope == GlobalSearchScope::Media {
                            let cols = ((ui.available_width() + 8.0) / 132.0).floor().max(2.0) as usize;
                            let card_w = ((ui.available_width()
                                - (cols.saturating_sub(1) as f32) * 8.0)
                                / cols as f32)
                                .clamp(108.0, 156.0);
                            for row in self.global_search_hits.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    for hit in row {
                                        let ev = render_media_search_card(
                                            ui,
                                            &hit.msg,
                                            &hit.conv_name,
                                            card_w,
                                            false,
                                            &self.media_textures,
                                            &self.failed_images,
                                            &self.failed_image_reasons,
                                            &t,
                                            &mut queue_media,
                                        );
                                        if ev.retry_media {
                                            retry_media.push((
                                                hit.msg.thumb_url.clone(),
                                                hit.msg.file_url.clone(),
                                                is_video_msg_type(&hit.msg.msg_type),
                                            ));
                                        } else if ev.open_preview {
                                            if is_video_msg_type(&hit.msg.msg_type) {
                                                let u = if is_safe_http_url(&hit.msg.file_url) {
                                                    hit.msg.file_url.as_str()
                                                } else if is_safe_http_url(&hit.msg.thumb_url) {
                                                    hit.msg.thumb_url.as_str()
                                                } else {
                                                    ""
                                                };
                                                if !u.is_empty() {
                                                    open_external = Some(u.to_string());
                                                }
                                            } else {
                                                open_lightbox_global = Some((
                                                    hit.conv_id.clone(),
                                                    hit.msg.msg_id.clone(),
                                                    hit.msg.thumb_url.clone(),
                                                    hit.msg.file_url.clone(),
                                                ));
                                            }
                                        } else if ev.jump_msg {
                                            jump_hit = Some(hit.clone());
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                            }
                        } else {
                            for hit in &self.global_search_hits {
                                let res_cr = CornerRadius::same(if t.widget_radius <= 4 {
                                    4
                                } else {
                                    10
                                });
                                Frame::new()
                                    .fill(t.card_bg)
                                    .stroke(Stroke::new(1.0_f32, t.border))
                                    .corner_radius(res_cr)
                                    .inner_margin(Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            if is_visual_media_msg(&hit.msg) {
                                                let (t_rect, t_resp) = ui.allocate_exact_size(
                                                    Vec2::splat(42.0),
                                                    Sense::click(),
                                                );
                                                paint_media_thumb_box(
                                                    ui,
                                                    t_rect,
                                                    &hit.msg,
                                                    false,
                                                    &self.media_textures,
                                                    &self.failed_images,
                                                    &self.failed_image_reasons,
                                                    &t,
                                                    &mut queue_media,
                                                );
                                                let thumb_u = best_preview_thumb_url_in_cache(
                                                    &hit.msg,
                                                    &self.failed_images,
                                                    Some(&self.media_textures),
                                                );
                                                let is_vid = is_video_msg_type(&hit.msg.msg_type);
                                                let has_any_http =
                                                    is_safe_http_url(&hit.msg.thumb_url)
                                                        || is_safe_http_url(&hit.msg.file_url);
                                                let has_fail = thumb_u.is_empty() && has_any_http;
                                                t_resp.context_menu(|ui| {
                                                    if !is_vid && has_fail
                                                        && ui.button("Thử tải lại ảnh").clicked()
                                                    {
                                                        retry_media.push((
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                            false,
                                                        ));
                                                        ui.close_menu();
                                                    } else if is_vid && has_fail
                                                        && ui.button("Thử tải lại ảnh xem trước").clicked()
                                                    {
                                                        retry_media.push((
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                            true,
                                                        ));
                                                        ui.close_menu();
                                                    }
                                                });
                                                if t_resp.clicked() {
                                                    if is_vid {
                                                        let u = if is_safe_http_url(&hit.msg.file_url) {
                                                            hit.msg.file_url.as_str()
                                                        } else if is_safe_http_url(&hit.msg.thumb_url) {
                                                            hit.msg.thumb_url.as_str()
                                                        } else {
                                                            ""
                                                        };
                                                        if has_fail && u.is_empty() {
                                                            retry_media.push((
                                                                hit.msg.thumb_url.clone(),
                                                                hit.msg.file_url.clone(),
                                                                true,
                                                            ));
                                                        } else if !u.is_empty() {
                                                            open_external = Some(u.to_string());
                                                        }
                                                    } else if has_fail {
                                                        retry_media.push((
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                            false,
                                                        ));
                                                    } else if !thumb_u.is_empty()
                                                        || is_safe_http_url(&hit.msg.file_url)
                                                    {
                                                        open_lightbox_global = Some((
                                                            hit.conv_id.clone(),
                                                            hit.msg.msg_id.clone(),
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                        ));
                                                    }
                                                }
                                            }
                                            let body_w = ui.available_width().max(80.0);
                                            ui.vertical(|ui| {
                                                ui.set_max_width(body_w);
                                                let _ = render_right_action_row(
                                                    ui,
                                                    24.0,
                                                    |ui| {
                                                        if hit.msg.msg_id.is_empty() {
                                                            if paint_pill_button(
                                                                ui,
                                                                "Mở chat",
                                                                false,
                                                                CornerRadius::same(9),
                                                                &t,
                                                            )
                                                            .clicked()
                                                            {
                                                                jump_hit = Some(hit.clone());
                                                            }
                                                        } else if paint_pill_button(
                                                            ui,
                                                            "Nhảy tới tin",
                                                            false,
                                                            CornerRadius::same(9),
                                                            &t,
                                                        )
                                                        .clicked()
                                                        {
                                                            jump_hit = Some(hit.clone());
                                                        }
                                                        if hit.msg.timestamp_ms > 0 {
                                                            ui.label(
                                                                RichText::new(format_search_ts(
                                                                    hit.msg.timestamp_ms,
                                                                ))
                                                                .size(10.5)
                                                                .color(t.text_muted),
                                                            );
                                                        }
                                                    },
                                                    |ui| {
                                                        let lw = ui.available_width().max(40.0);
                                                        let tag_reserve =
                                                            if hit.is_group { 48.0 } else { 0.0 };
                                                        ui.scope(|ui| {
                                                            ui.set_max_width(
                                                                (lw - tag_reserve).max(32.0),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&hit.conv_name)
                                                                        .size(13.0)
                                                                        .strong()
                                                                        .color(t.accent),
                                                                )
                                                                .truncate(),
                                                            );
                                                        });
                                                        if hit.is_group {
                                                            ui.label(
                                                                RichText::new("[Nhóm]")
                                                                    .size(11.0)
                                                                    .color(t.text_muted),
                                                            );
                                                        }
                                                    },
                                                );
                                                let body = if !hit.msg.content.is_empty() {
                                                    clamp_ui_text(&hit.msg.content.replace('\n', " "), 110)
                                                } else {
                                                    hit.msg.file_url.clone()
                                                };
                                                if !body.is_empty() {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(body)
                                                                .size(12.0)
                                                                .color(t.text_primary),
                                                        )
                                                        .wrap(),
                                                    );
                                                }
                                            });
                                        });
                                    });
                                ui.add_space(4.0);
                            }
                        }
                    });
            });

        if !open {
            self.close_global_search();
        }
        for u in queue_media {
            self.request_image_once(&u, false);
        }
        for (tu, fu, is_vid) in retry_media {
            self.retry_failed_media(&tu, &fu, is_vid);
        }
        if let Some(u) = open_external {
            self.open_external_url(&u);
        }
        if let Some((conv_id, msg_id, thumb_u, file_u)) = open_lightbox_global {
            let items: Vec<ChatMessage> = self
                .global_search_hits
                .iter()
                .filter(|h| h.conv_id == conv_id)
                .map(|h| {
                    let mut m = h.msg.clone();
                    if m.conv_id.is_empty() {
                        m.conv_id = h.conv_id.clone();
                    }
                    m
                })
                .collect();
            self.open_image_lightbox_scoped(&items, &conv_id, &msg_id, &thumb_u, &file_u);
        }
        if open
            && open_dm.is_none()
            && open_conv_id.is_none()
            && jump_hit.is_none()
            && advance_search_debounce(
                ctx,
                &mut self.global_search_debounce_at,
                trigger_search_now,
                schedule_search_debounce,
            )
        {
            self.trigger_global_search();
        }
        if lookup_phone {
            let p = self.phone_lookup_input.trim().to_string();
            if !p.is_empty() {
                self.phone_lookup_loading = true;
                self.phone_lookup_error = None;
                let _ = self.worker.tx.send(UiCommand::LookupUserByPhone { phone: p });
            }
        }
        if let Some(u) = open_dm {
            self.close_global_search();
            let canon = canonical_conv_id(&u.uid, false);
            if !canon.is_empty() {
                let _ = self.worker.tx.send(UiCommand::OpenDirectChatWithUser {
                    uid: canon.clone(),
                    display_name: u.display_name,
                    avatar_url: u.avatar_url,
                });
                self.switch_conversation(canon);
            }
        }
        if let Some(cid) = open_conv_id {
            self.close_global_search();
            self.select_conversation(cid);
        }
        if let Some(hit) = jump_hit {
            self.close_global_search();
            if hit.msg.msg_id.is_empty() {
                self.select_conversation(hit.conv_id);
            } else {
                self.jump_to_message(hit.conv_id, hit.msg.msg_id, hit.msg.timestamp_ms);
            }
        }
    }

    fn render_map_modal(&mut self, ctx: &egui::Context) {
        let Some(mut mm) = self.map_modal.take() else {
            return;
        };
        let t = self.theme.spec();
        let mut open = true;
        let mut trigger_place_search = false;
        let mut trigger_send = false;
        let mut open_external: Option<String> = None;
        let mut queue_tiles: Vec<String> = Vec::new();
        let title = if mm.pick_mode {
            "Chọn và gửi vị trí trên bản đồ (OpenStreetMap)"
        } else {
            "Xem vị trí trên bản đồ (OpenStreetMap)"
        };

        let max_sz = modal_inner_max_size(ctx, Vec2::new(280.0, 200.0));
        let def_sz = Vec2::new(660.0, 560.0).min(max_sz);

        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(def_sz)
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let se = ui.add(
                        egui::TextEdit::singleline(&mut mm.search_query)
                            .id(egui::Id::new("lvz_map_search_input"))
                            .hint_text("Tìm địa điểm (Nominatim OSM)...")
                            .interactive(self.lightbox.is_none())
                            .desired_width((ui.available_width() - 230.0).clamp(110.0, 320.0)),
                    );
                    if se.has_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                        trigger_place_search = true;
                    }
                    if ui.button("Tìm điểm").clicked() {
                        trigger_place_search = true;
                    }
                    if ui.small_button("−").on_hover_text("Thu nhỏ").clicked() {
                        mm.zoom = mm.zoom.saturating_sub(1).max(4);
                    }
                    ui.label(RichText::new(format!("Z{}", mm.zoom)).size(12.0).strong());
                    if ui.small_button("+").on_hover_text("Phóng to").clicked() {
                        mm.zoom = (mm.zoom + 1).min(18);
                    }
                    if ui.small_button("Về ghim").clicked() {
                        mm.center_lat = mm.marker_lat;
                        mm.center_lon = mm.marker_lon;
                    }
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Tọa độ:").size(11.5).color(t.text_muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut mm.coord_input)
                            .hint_text("lat, lon (VD: 10.7769, 106.7009)")
                            .interactive(self.lightbox.is_none())
                            .desired_width(185.0_f32.min((ui.available_width() - 120.0).max(100.0))),
                    );
                    if ui.small_button("Đi tới tọa độ").clicked() {
                        if let Some((lat, lon)) = parse_lat_lon_pair(&mm.coord_input) {
                            mm.center_lat = lat;
                            mm.center_lon = lon;
                            mm.marker_lat = lat;
                            mm.marker_lon = lon;
                            mm.error = None;
                        } else {
                            mm.error = Some("Tọa độ không hợp lệ (dùng dạng lat, lon)".to_string());
                        }
                    }
                    if mm.searching {
                        ui.spinner();
                    }
                });
                if let Some(err) = &mm.error {
                    ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                }
                if !mm.place_results.is_empty() {
                    ui.add_space(4.0);
                    ScrollArea::vertical()
                        .id_salt("map-place-hits")
                        .max_height(88.0)
                        .show(ui, |ui| {
                            let mut picked: Option<PlaceHit> = None;
                            for hit in &mm.place_results {
                                if ui.selectable_label(false, &hit.display_name).clicked() {
                                    picked = Some(hit.clone());
                                }
                            }
                            if let Some(p) = picked {
                                mm.center_lat = p.lat;
                                mm.center_lon = p.lon;
                                mm.marker_lat = p.lat;
                                mm.marker_lon = p.lon;
                                mm.zoom = 15;
                                mm.coord_input = format!("{:.6}, {:.6}", p.lat, p.lon);
                                mm.label = p
                                    .display_name
                                    .split(',')
                                    .next()
                                    .unwrap_or(&p.display_name)
                                    .trim()
                                    .to_string();
                                mm.place_results.clear();
                            }
                        });
                }

                ui.add_space(6.0);
                let footer_reserve = if mm.pick_mode { 76.0 } else { 40.0 };
                let map_h = (ui.available_height() - footer_reserve).max(140.0);
                let map_size = Vec2::new(ui.available_width().max(220.0), map_h);
                let (map_rect, resp) = ui.allocate_exact_size(map_size, Sense::click_and_drag());
                let vc = map_rect.center();

                if resp.dragged() {
                    let delta = resp.drag_delta();
                    let n = (1u32 << mm.zoom) as f64;
                    let (cx, cy, cpx, cpy) = lat_lon_to_tile_xy(mm.center_lat, mm.center_lon, mm.zoom);
                    let cur_x = cx as f64 + cpx as f64 / 256.0;
                    let cur_y = cy as f64 + cpy as f64 / 256.0;
                    let next_x = (cur_x - delta.x as f64 / 256.0).rem_euclid(n);
                    let next_y = (cur_y - delta.y as f64 / 256.0).clamp(0.0, n - 1e-6);
                    let (nlat, nlon) = tile_xy_to_lat_lon(next_x, next_y, mm.zoom);
                    mm.center_lat = nlat;
                    mm.center_lon = nlon;
                }
                if resp.hovered() {
                    let raw_y = ctx.input(|i| i.raw_scroll_delta.y);
                    let can_step = mm
                        .last_wheel_zoom
                        .is_none_or(|t0| t0.elapsed() >= Duration::from_millis(80));
                    let step = consume_wheel_zoom_steps(&mut mm.wheel_accum, raw_y, 24.0, can_step);
                    if step > 0 {
                        mm.zoom = (mm.zoom + 1).min(18);
                        mm.last_wheel_zoom = Some(Instant::now());
                    } else if step < 0 {
                        mm.zoom = mm.zoom.saturating_sub(1).max(4);
                        mm.last_wheel_zoom = Some(Instant::now());
                    }
                }
                if mm.pick_mode && resp.clicked() {
                    if let Some(pos) = resp.interact_pointer_pos() {
                        let offset = pos - vc;
                        let n = (1u32 << mm.zoom) as f64;
                        let (cx, cy, cpx, cpy) =
                            lat_lon_to_tile_xy(mm.center_lat, mm.center_lon, mm.zoom);
                        let cur_x = cx as f64 + cpx as f64 / 256.0;
                        let cur_y = cy as f64 + cpy as f64 / 256.0;
                        let pick_x = (cur_x + offset.x as f64 / 256.0).rem_euclid(n);
                        let pick_y = (cur_y + offset.y as f64 / 256.0).clamp(0.0, n - 1e-6);
                        let (plat, plon) = tile_xy_to_lat_lon(pick_x, pick_y, mm.zoom);
                        mm.marker_lat = plat;
                        mm.marker_lon = plon;
                        mm.coord_input = format!("{plat:.6}, {plon:.6}");
                    }
                }

                ui.painter().rect_filled(map_rect, CornerRadius::same(6), t.input_bg);
                let clip_p = ui.painter().with_clip_rect(map_rect);
                let (cx, cy, cpx, cpy) = lat_lon_to_tile_xy(mm.center_lat, mm.center_lon, mm.zoom);
                let base_min = Pos2::new(vc.x - cpx, vc.y - cpy);
                let limit = 1i32 << mm.zoom;
                let (min_dx, max_dx, min_dy, max_dy) =
                    visible_tile_offset_bounds(map_rect.width(), map_rect.height(), cpx, cpy);
                for dy in min_dy..=max_dy {
                    let nty = cy + dy;
                    if nty < 0 || nty >= limit {
                        continue;
                    }
                    for dx in min_dx..=max_dx {
                        let tile_rect = Rect::from_min_size(
                            Pos2::new(
                                base_min.x + dx as f32 * 256.0,
                                base_min.y + dy as f32 * 256.0,
                            ),
                            Vec2::splat(256.0),
                        );
                        if !tile_rect.intersects(map_rect) {
                            continue;
                        }
                        let url = osm_tile_url(mm.zoom, cx + dx, nty);
                        if let Some((tex, _)) = self.osm_textures.get(&url) {
                            clip_p.image(
                                tex.id(),
                                tile_rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else if !self.failed_images.contains(&url) {
                            queue_tiles.push(url);
                        }
                    }
                }

                let (mx, my, mpx, mpy) = lat_lon_to_tile_xy(mm.marker_lat, mm.marker_lon, mm.zoom);
                let ctx_f = cx as f64 + cpx as f64 / 256.0;
                let cty_f = cy as f64 + cpy as f64 / 256.0;
                let mtx_f = mx as f64 + mpx as f64 / 256.0;
                let mty_f = my as f64 + mpy as f64 / 256.0;
                let pin_dx = wrapped_tile_delta_x(mtx_f, ctx_f, mm.zoom);
                let pin_pos = vc
                    + Vec2::new(
                        (pin_dx * 256.0) as f32,
                        ((mty_f - cty_f) * 256.0) as f32,
                    );
                if map_rect.expand(20.0).contains(pin_pos) {
                    clip_p.circle_filled(pin_pos, 10.0, Color32::from_rgb(225, 45, 57));
                    clip_p.circle_stroke(pin_pos, 10.0, Stroke::new(2.2_f32, Color32::WHITE));
                    clip_p.circle_filled(pin_pos, 3.0, Color32::WHITE);
                }
                paint_osm_attribution_pill(&clip_p, map_rect, 10.0, &t);
                ui.painter().rect_stroke(
                    map_rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0_f32, t.border),
                    egui::StrokeKind::Inside,
                );

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("Google Maps").clicked() {
                        open_external = Some(google_maps_url(mm.marker_lat, mm.marker_lon));
                    }
                    if ui.small_button("OpenStreetMap").clicked() {
                        open_external = Some(osm_web_url(mm.marker_lat, mm.marker_lon, mm.zoom));
                    }
                    if ui.small_button("Chép tọa độ").clicked() {
                        ctx.copy_text(format!("{:.6}, {:.6}", mm.marker_lat, mm.marker_lon));
                    }
                    ui.label(
                        RichText::new(format!("{:.6}, {:.6}", mm.marker_lat, mm.marker_lon))
                            .size(11.5)
                            .color(t.text_muted),
                    );
                });

                if mm.pick_mode {
                    ui.add_space(6.0);
                    let _ = render_right_action_row(
                        ui,
                        30.0,
                        |ui| {
                            if paint_gradient_cta_button(
                                ui,
                                "Gửi vị trí",
                                Vec2::new(98.0, 28.0),
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                trigger_send = true;
                            }
                        },
                        |ui| {
                            ui.label(RichText::new("Nhãn vị trí:").size(12.0).color(t.text_muted));
                            ui.add(
                                egui::TextEdit::singleline(&mut mm.label)
                                    .hint_text("Tên địa điểm...")
                                    .interactive(self.lightbox.is_none())
                                    .desired_width(ui.available_width().max(80.0)),
                            );
                        },
                    );
                }
            });

        for u in queue_tiles {
            self.request_image_once(&u, false);
        }
        if let Some(u) = open_external {
            self.open_external_url(&u);
        }
        if trigger_place_search {
            let q = mm.search_query.trim().to_string();
            if !q.is_empty() {
                self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
                mm.searching = true;
                mm.error = None;
                let _ = self.worker.tx.send(UiCommand::SearchMapPlaces {
                    req_id: self.map_search_req_id,
                    query: q,
                });
            }
        }
        if trigger_send {
            if let (Some(conv_id), Some(peer_id)) =
                (mm.target_conv_id.clone(), mm.target_peer_id.clone())
            {
                let _ = self.worker.tx.send(UiCommand::SendLocation {
                    conv_id,
                    peer_id,
                    is_group: mm.target_is_group,
                    lat: mm.marker_lat,
                    lon: mm.marker_lon,
                    label: mm.label.clone(),
                });
                open = false;
            }
        }
        if open {
            self.map_modal = Some(mm);
        } else {
            self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
        }
    }

    fn render_forward_modal(&mut self, ctx: &egui::Context) {
        let Some(mut fm) = self.forward_modal.take() else {
            return;
        };
        let t = self.theme.spec();
        let mut open = true;
        let mut close_clicked = false;
        let mut do_send = false;
        let convs = self.conversations.clone();

        let max_sz = modal_inner_max_size(ctx, Vec2::new(260.0, 180.0));
        let def_sz = Vec2::new(430.0, 480.0).min(max_sz);

        egui::Window::new("Chuyển tiếp tin nhắn")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(def_sz)
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(t.card_bg)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .corner_radius(CornerRadius::same(t.widget_radius))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        let preview = if !fm.msg.content.is_empty() {
                            clamp_ui_text(&fm.msg.content.replace('\n', " "), 120)
                        } else {
                            fm.msg.file_url.clone()
                        };
                        ui.add(
                            egui::Label::new(RichText::new(preview).size(12.0).color(t.text_primary))
                                .wrap(),
                        );
                    });
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut fm.filter)
                        .id(egui::Id::new("lvz_forward_filter_input"))
                        .hint_text("Tìm hội thoại để chuyển tiếp...")
                        .interactive(self.lightbox.is_none())
                        .desired_width(ui.available_width()),
                );
                ui.add_space(6.0);
                let q = fm.filter.trim().to_lowercase();
                let list_h = (ui.available_height() - 48.0).clamp(100.0, 280.0);
                ScrollArea::vertical()
                    .id_salt("forward-conv-list")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for c in convs
                            .iter()
                            .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q))
                        {
                            let mut checked = fm.selected_conv_ids.contains(&c.id);
                            let label = if c.is_group {
                                format!("{} [Nhóm]", c.name)
                            } else {
                                c.name.clone()
                            };
                            if ui.checkbox(&mut checked, label).changed() {
                                if checked {
                                    fm.selected_conv_ids.insert(c.id.clone());
                                } else {
                                    fm.selected_conv_ids.remove(&c.id);
                                }
                            }
                        }
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let count = fm.selected_conv_ids.len();
                    if count > 0 {
                        if paint_gradient_cta_button(
                            ui,
                            &format!("Chuyển tiếp ({count})"),
                            Vec2::new(132.0, 30.0),
                            CornerRadius::same(10),
                            &t,
                        )
                        .clicked()
                        {
                            do_send = true;
                        }
                    } else {
                        ui.add_enabled(
                            false,
                            egui::Button::new(
                                RichText::new("Chuyển tiếp (0)")
                                    .color(t.text_muted)
                                    .strong(),
                            )
                            .fill(t.input_bg),
                        );
                    }
                    if paint_pill_button(ui, "Hủy", false, CornerRadius::same(10), &t).clicked() {
                        close_clicked = true;
                    }
                });
            });

        if close_clicked {
            open = false;
        }

        if do_send {
            let targets: Vec<(String, String, bool)> = convs
                .iter()
                .filter(|c| fm.selected_conv_ids.contains(&c.id))
                .map(|c| (c.id.clone(), c.peer_id.clone(), c.is_group))
                .collect();
            for (target_conv_id, target_peer_id, target_is_group) in targets {
                let _ = self.worker.tx.send(UiCommand::ForwardMessage {
                    target_conv_id,
                    target_peer_id,
                    target_is_group,
                    msg: Box::new(fm.msg.clone()),
                });
            }
            open = false;
        }
        if open {
            self.forward_modal = Some(fm);
        }
    }

    fn render_group_call_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.group_call_modal.take() else {
            return;
        };
        let t = self.theme.spec();
        let mut open = true;
        let mut start_clicked = false;
        let mut cancel_clicked = false;
        let mut queue_avatars: Vec<String> = Vec::new();
        let is_loading = self.group_members_loading.contains(&modal.conv_id);
        let load_err = self.group_members_error.get(&modal.conv_id).cloned();
        let members = self
            .group_members_cache
            .get(&modal.conv_id)
            .map(|(_, arc_m)| Arc::clone(arc_m))
            .unwrap_or_default();

        let max_sz = modal_inner_max_size(ctx, Vec2::new(260.0, 180.0));
        let def_sz = Vec2::new(430.0, 480.0).min(max_sz);

        egui::Window::new(format!("Gọi nhóm — {}", clamp_ui_text(&modal.conv_name, 36)))
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(def_sz)
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Loại cuộc gọi:").size(12.5).color(t.text_muted));
                    if paint_pill_button(ui, "Gọi thoại", !modal.is_video, CornerRadius::same(10), &t)
                        .clicked()
                    {
                        modal.is_video = false;
                    }
                    if paint_pill_button(ui, "Gọi video", modal.is_video, CornerRadius::same(10), &t)
                        .clicked()
                    {
                        modal.is_video = true;
                    }
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let count = modal.selected_uids.len();
                    ui.label(
                        RichText::new(format!("Chọn thành viên tham gia (Đã chọn {count}/7):"))
                            .size(12.0)
                            .strong()
                            .color(t.text_primary),
                    );
                });
                ui.add_space(4.0);

                if is_loading {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Đang tải danh sách thành viên...").size(12.0));
                    });
                }
                if let Some(err) = &load_err {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                        if !is_loading
                            && paint_pill_button(ui, "Thử tải lại", false, CornerRadius::same(9), &t)
                                .clicked()
                        {
                            self.group_members_loading.insert(modal.conv_id.clone());
                            let _ = self.worker.tx.send(UiCommand::LoadGroupMembers {
                                conv_id: modal.conv_id.clone(),
                                peer_id: modal.peer_id.clone(),
                            });
                        }
                    });
                }

                let list_h = (ui.available_height() - 48.0).clamp(100.0, 290.0);
                ScrollArea::vertical()
                    .id_salt(("group-call-member-list", &modal.conv_id))
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let others: Vec<&GroupMemberItem> = members
                            .iter()
                            .filter(|m| !m.uid.is_empty() && m.uid != self.logged_uid)
                            .collect();
                        if others.is_empty() && !is_loading {
                            ui.label(
                                RichText::new("Chưa có dữ liệu thành viên nhóm.")
                                    .size(12.0)
                                    .color(t.text_muted),
                            );
                        }
                        for m in others {
                            if !m.avatar_url.is_empty()
                                && !self.avatar_textures.contains_key(&m.avatar_url)
                                && !self.failed_images.contains(&m.avatar_url)
                            {
                                queue_avatars.push(m.avatar_url.clone());
                            }
                            let mut checked = modal.selected_uids.contains(&m.uid);
                            let can_check = checked || modal.selected_uids.len() < 7;
                            ui.horizontal(|ui| {
                                ui.add_enabled_ui(can_check, |ui| {
                                    if ui.checkbox(&mut checked, "").changed() {
                                        if checked && modal.selected_uids.len() < 7 {
                                            modal.selected_uids.insert(m.uid.clone());
                                        } else {
                                            modal.selected_uids.remove(&m.uid);
                                        }
                                    }
                                });
                                render_avatar_with_cache(
                                    ui,
                                    &self.avatar_textures,
                                    &m.avatar_url,
                                    &m.name,
                                    false,
                                    26.0,
                                    None,
                                );
                                ui.vertical(|ui| {
                                    let disp = if m.name.trim().is_empty() {
                                        m.uid.as_str()
                                    } else {
                                        m.name.as_str()
                                    };
                                    ui.label(RichText::new(disp).size(12.5).color(t.text_primary));
                                    if !m.role.is_empty() {
                                        ui.label(
                                            RichText::new(&m.role).size(10.5).color(t.accent),
                                        );
                                    }
                                });
                            });
                            ui.add_space(3.0);
                        }
                    });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let count = modal.selected_uids.len();
                    if count > 0 {
                        if paint_gradient_cta_button(
                            ui,
                            &format!("Bắt đầu gọi ({count})"),
                            Vec2::new(138.0, 30.0),
                            CornerRadius::same(10),
                            &t,
                        )
                        .clicked()
                        {
                            start_clicked = true;
                        }
                    } else {
                        ui.add_enabled(
                            false,
                            egui::Button::new(
                                RichText::new("Bắt đầu gọi (0)")
                                    .color(t.text_muted)
                                    .strong(),
                            )
                            .fill(t.input_bg),
                        );
                    }
                    if paint_pill_button(ui, "Hủy", false, CornerRadius::same(10), &t).clicked() {
                        cancel_clicked = true;
                    }
                });
            });

        for av in queue_avatars {
            self.request_image_once(&av, true);
        }
        if cancel_clicked {
            open = false;
        }
        if start_clicked {
            let ordered_ids: Vec<String> = members
                .iter()
                .filter(|m| modal.selected_uids.contains(&m.uid))
                .map(|m| m.uid.clone())
                .collect();
            let callee_ids = if ordered_ids.is_empty() {
                modal.selected_uids.iter().cloned().collect()
            } else {
                ordered_ids
            };
            let _ = self.worker.tx.send(UiCommand::StartGroupCall {
                conv_id: modal.conv_id.clone(),
                peer_id: modal.peer_id.clone(),
                is_video: modal.is_video,
                callee_ids,
            });
            open = false;
        }
        if open {
            self.group_call_modal = Some(modal);
        }
    }

    fn render_toast_overlay(&self, ctx: &egui::Context) {
        let Some((text, is_error, _)) = &self.toast else {
            return;
        };
        let t = self.theme.spec();
        let accent_col = if *is_error { t.error_fg } else { t.accent };
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("lvz-toast-overlay"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
            .constrain_to(screen)
            .show(ctx, |ui| {
                let cr = CornerRadius::same(14);
                let slot = ui.painter().add(Shape::Noop);
                let resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(cr)
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width((screen.width() - 56.0).clamp(180.0, 560.0));
                        ui.horizontal(|ui| {
                            let (dot_r, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().circle_filled(dot_r.center(), 4.0, accent_col);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .size(12.5)
                                        .strong()
                                        .color(t.text_primary),
                                )
                                .wrap(),
                            );
                        });
                    });
                paint_elevated_card_bg(
                    ui.painter(),
                    slot,
                    resp.response.rect,
                    cr,
                    t.card_bg,
                    Stroke::new(1.5_f32, accent_col),
                    Some((t.shadow_color, 16, [0, 4])),
                );
            });
    }

    fn next_file_download_req_id(&mut self) -> u64 {
        let id = self.file_download_next_req_id.max(1);
        self.file_download_next_req_id = id.wrapping_add(1).max(1);
        id
    }

    fn trigger_attached_file_download(&mut self, msg: &ChatMessage) {
        let url = msg.file_url.trim().to_string();
        if !is_safe_http_url(&url) {
            self.toast = Some((
                "Liên kết tệp không hợp lệ.".to_string(),
                true,
                Instant::now(),
            ));
            return;
        }
        let suggested_name = build_suggested_attachment_name(msg);
        let req_id = self.next_file_download_req_id();
        if has_plausible_file_extension(&suggested_name) {
            match pick_save_download_path(&suggested_name, "Lưu tệp đính kèm") {
                Ok(Some(dest_path)) => {
                    self.file_download_status = Some(FileDownloadUiState::Downloading {
                        req_id,
                        filename: suggested_name.clone(),
                        downloaded: 0,
                        total: None,
                    });
                    let _ = self.worker.tx.send(UiCommand::DownloadAttachedFile {
                        req_id,
                        url,
                        suggested_name,
                        dest_path: Some(dest_path),
                    });
                }
                Ok(None) => {
                    self.toast = Some(("Đã hủy lưu tệp.".to_string(), false, Instant::now()));
                }
                Err(e) => {
                    self.file_download_status =
                        Some(FileDownloadUiState::Failed { error: e.clone() });
                    self.toast = Some((e, true, Instant::now()));
                }
            }
        } else {
            let display_name = if suggested_name.is_empty() {
                "Đang xác định tên tệp...".to_string()
            } else {
                suggested_name.clone()
            };
            self.file_download_status = Some(FileDownloadUiState::Downloading {
                req_id,
                filename: display_name,
                downloaded: 0,
                total: None,
            });
            let _ = self.worker.tx.send(UiCommand::DownloadAttachedFile {
                req_id,
                url,
                suggested_name,
                dest_path: None,
            });
        }
    }

    fn render_file_download_overlay(&mut self, ctx: &egui::Context) {
        let Some(state) = self.file_download_status.clone() else {
            return;
        };
        let t = self.theme.spec();
        let screen = ctx.screen_rect();
        let y_offset = if self.toast.is_some() { -72.0 } else { -24.0 };
        let mut clear_state = false;
        let mut open_path: Option<PathBuf> = None;
        let mut reveal_path: Option<PathBuf> = None;

        egui::Area::new(egui::Id::new("lvz-file-download-overlay"))
            .order(egui::Order::Tooltip)
            .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, y_offset))
            .constrain_to(screen)
            .show(ctx, |ui| {
                let cr = CornerRadius::same(14);
                let slot = ui.painter().add(Shape::Noop);
                let stroke_col = match &state {
                    FileDownloadUiState::Failed { .. } => t.error_fg,
                    _ => t.accent,
                };
                let resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(cr)
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width((screen.width() - 56.0).clamp(220.0, 560.0));
                        match &state {
                            FileDownloadUiState::Downloading {
                                req_id: _,
                                filename,
                                downloaded,
                                total,
                            } => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                    ui.label(
                                        RichText::new(format!("Đang tải: {filename}"))
                                            .size(12.0)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    let progress_txt = match total {
                                        Some(tot) if *tot > 0 => format!(
                                            "{} / {}",
                                            format_file_size(*downloaded),
                                            format_file_size(*tot)
                                        ),
                                        _ => format_file_size(*downloaded),
                                    };
                                    ui.label(
                                        RichText::new(progress_txt)
                                            .size(11.5)
                                            .color(t.text_muted),
                                    );
                                });
                                if let Some(tot) = total {
                                    if *tot > 0 {
                                        let frac = (*downloaded as f32 / *tot as f32).clamp(0.0, 1.0);
                                        ui.add_space(4.0);
                                        ui.add(egui::ProgressBar::new(frac).desired_height(6.0));
                                    }
                                }
                            }
                            FileDownloadUiState::Completed {
                                path,
                                filename,
                                bytes,
                            } => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    ui.label(
                                        RichText::new(format!(
                                            "Đã lưu: {} ({})",
                                            filename,
                                            format_file_size(*bytes)
                                        ))
                                        .size(12.0)
                                        .strong()
                                        .color(t.text_primary),
                                    );
                                    if paint_pill_button(
                                        ui,
                                        "Mở tệp",
                                        true,
                                        CornerRadius::same(8),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        open_path = Some(path.clone());
                                    }
                                    if paint_pill_button(
                                        ui,
                                        "Mở thư mục",
                                        false,
                                        CornerRadius::same(8),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        reveal_path = Some(path.clone());
                                    }
                                    if ui.small_button("×").clicked() {
                                        clear_state = true;
                                    }
                                });
                            }
                            FileDownloadUiState::Failed { error } => {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    ui.label(
                                        RichText::new(format!("Lỗi tải tệp: {error}"))
                                            .size(12.0)
                                            .strong()
                                            .color(t.error_fg),
                                    );
                                    if ui.small_button("×").clicked() {
                                        clear_state = true;
                                    }
                                });
                            }
                        }
                    });
                paint_elevated_card_bg(
                    ui.painter(),
                    slot,
                    resp.response.rect,
                    cr,
                    t.card_bg,
                    Stroke::new(1.5_f32, stroke_col),
                    Some((t.shadow_color, 16, [0, 4])),
                );
            });

        if let Some(path) = open_path {
            if let Err(e) = open_local_file_with_shell(&path) {
                self.toast = Some((e, true, Instant::now()));
            }
        }
        if let Some(path) = reveal_path {
            if let Err(e) = reveal_file_in_explorer(&path) {
                self.toast = Some((e, true, Instant::now()));
            }
        }
        if clear_state {
            self.file_download_status = None;
        }
    }

    fn render_log_drawer(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("zalo-debug-log")
            .default_height(160.0)
            .height_range(100.0..=420.0)
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Protocol & WebSocket Logs").strong().size(12.0));
                });
                ui.separator();
                ScrollArea::vertical()
                    .id_salt("debug-log-scroll")
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.logs {
                            ui.label(RichText::new(line).monospace().size(11.5));
                        }
                    });
            });
    }

    fn spawn_profile_instance(&mut self, profile: Option<&str>) {
        let (canonical_key, launch_arg) = match profile {
            None => {
                if self.active_profile.is_none() {
                    self.account_launch_error =
                        Some("Profile 'default' đang được mở ở cửa sổ hiện tại.".to_string());
                    return;
                }
                ("default".to_string(), None)
            }
            Some(raw) => match validate_new_profile_input(raw, self.active_profile.as_deref()) {
                Ok(clean) => (clean.clone(), Some(clean)),
                Err(msg) => {
                    self.account_launch_error = Some(msg);
                    return;
                }
            },
        };

        self.recently_launched_profiles
            .retain(|_, ts| ts.elapsed() < Duration::from_secs(60));
        if self
            .recently_launched_profiles
            .get(&canonical_key)
            .is_some_and(|ts| ts.elapsed() < Duration::from_secs(5))
        {
            self.account_launch_error = Some(format!(
                "Profile '{canonical_key}' vừa được khởi chạy, vui lòng đợi vài giây."
            ));
            return;
        }

        match std::env::current_exe() {
            Ok(exe) => {
                let mut cmd = std::process::Command::new(exe);
                // Never inherit parent LVZ_PROFILE env var — critical when spawning `default`.
                cmd.env_remove("LVZ_PROFILE");
                if let Some(p) = &launch_arg {
                    cmd.arg("--profile").arg(p);
                }
                match cmd.spawn() {
                    Ok(_) => {
                        self.recently_launched_profiles
                            .insert(canonical_key, Instant::now());
                        self.account_launch_error = None;
                        self.refresh_accounts_modal_cache();
                    }
                    Err(e) => {
                        self.account_launch_error = Some(format!("Không mở được cửa sổ mới: {e}"));
                    }
                }
            }
            Err(e) => {
                self.account_launch_error = Some(format!("Không xác định được LVZ.exe: {e}"));
            }
        }
    }

    fn render_theme_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_theme_modal;
        let cur = self.theme;
        let t = cur.spec();
        let mut chosen: Option<ThemePreset> = None;

        let max_sz = modal_inner_max_size(ctx, Vec2::new(260.0, 180.0));
        let max_modal_w = max_sz.x;
        let max_modal_h = max_sz.y;
        let cols: usize = if max_modal_w >= 736.0 {
            3
        } else if max_modal_w >= 490.0 {
            2
        } else {
            1
        };
        let card_w: f32 = if cols == 3 {
            220.0
        } else {
            ((max_modal_w - 44.0 - (cols.saturating_sub(1) as f32) * 32.0) / cols as f32)
                .clamp(170.0, 236.0)
        };
        let modal_w = (cols as f32 * (card_w + 20.0)
            + (cols.saturating_sub(1) as f32) * 10.0
            + 24.0)
            .min(max_modal_w);
        let max_grid_h = (max_modal_h - 110.0).clamp(140.0, 560.0);
        let rows = ThemePreset::ALL.len().div_ceil(cols);
        let est_grid_h = (rows as f32 * 116.0).min(max_grid_h);
        let est_modal_h = (est_grid_h + 106.0).min(max_modal_h);

        egui::Window::new("Phong cách giao diện LVZ (Style Studio)")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(Vec2::new(modal_w, est_modal_h))
            .max_size(Vec2::new(max_modal_w, max_modal_h))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("Chọn style pastel gradient hoặc cổ điển cho LVZ (tự động lưu theo profile; bấm Ctrl+Shift+T để đổi nhanh).")
                            .size(12.0)
                            .color(t.text_muted),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);

                ScrollArea::vertical()
                    .id_salt("lvz-theme-studio-scroll")
                    .max_height(max_grid_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Grid::new("lvz-theme-studio-grid")
                            .num_columns(cols)
                            .spacing([10.0, 10.0])
                            .show(ui, |ui| {
                                for (idx, &preset) in ThemePreset::ALL.iter().enumerate() {
                                    let is_active = preset == cur;
                                    let card_cr = CornerRadius::same(t.card_radius);
                                    let card_slot = ui.painter().add(Shape::Noop);
                                    let inner = Frame::new()
                                        .fill(Color32::TRANSPARENT)
                                        .corner_radius(card_cr)
                                        .inner_margin(Margin::same(9))
                                        .show(ui, |ui| {
                                            ui.vertical(|ui| {
                                                ui.set_width(card_w);
                                                ui.set_max_width(card_w);
                                                let (preview_rect, _) = ui.allocate_exact_size(
                                                    Vec2::new(card_w, 54.0),
                                                    Sense::hover(),
                                                );
                                                paint_theme_preview(
                                                    ui.painter(),
                                                    preview_rect,
                                                    preset,
                                                    is_active,
                                                );
                                                ui.add_space(6.0);
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(card_w, 20.0),
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        if is_active {
                                                            Frame::new()
                                                                .fill(Color32::from_rgba_unmultiplied(
                                                                    t.online_dot.r(),
                                                                    t.online_dot.g(),
                                                                    t.online_dot.b(),
                                                                    24,
                                                                ))
                                                                .corner_radius(CornerRadius::same(8))
                                                                .inner_margin(Margin::symmetric(6, 2))
                                                                .show(ui, |ui| {
                                                                    ui.label(
                                                                        RichText::new("Đang dùng")
                                                                            .size(10.0)
                                                                            .strong()
                                                                            .color(t.online_dot),
                                                                    );
                                                                });
                                                        }
                                                        ui.with_layout(
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(preset.display_name())
                                                                            .size(13.0)
                                                                            .strong()
                                                                            .color(if is_active {
                                                                                t.accent
                                                                            } else {
                                                                                t.text_primary
                                                                            }),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(preset.tagline())
                                                            .size(10.5)
                                                            .color(t.text_muted),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        });
                                    let card_resp = inner.response.interact(Sense::click());
                                    let hovered = card_resp.hovered();
                                    if is_active && t.has_gradients {
                                        paint_gradient_card_bg(
                                            ui.painter(),
                                            card_slot,
                                            card_resp.rect,
                                            card_cr,
                                            &t.sidebar_sel_stops(),
                                            GradientAxis::Horizontal,
                                            Some(Stroke::new(1.5_f32, t.accent)),
                                            Some((t.shadow_color, 10, [0, 3])),
                                        );
                                    } else {
                                        paint_elevated_card_bg(
                                            ui.painter(),
                                            card_slot,
                                            card_resp.rect,
                                            card_cr,
                                            if is_active {
                                                t.sidebar_item_selected
                                            } else if hovered {
                                                t.sidebar_item_hover
                                            } else {
                                                t.card_bg
                                            },
                                            Stroke::new(
                                                if is_active { 1.5_f32 } else { 1.0_f32 },
                                                if is_active || hovered {
                                                    t.accent
                                                } else {
                                                    t.border
                                                },
                                            ),
                                            if is_active {
                                                Some((t.shadow_color, 10, [0, 3]))
                                            } else {
                                                None
                                            },
                                        );
                                    }

                                    if card_resp.clicked() {
                                        chosen = Some(preset);
                                    }
                                    if idx % cols == cols - 1 {
                                        ui.end_row();
                                    }
                                }
                            });
                    });
            });

        self.show_theme_modal = open;
        if let Some(preset) = chosen {
            self.set_theme(ctx, preset);
        }
    }

    fn render_accounts_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_accounts_modal;
        let t = self.theme.spec();
        let current_label = self
            .active_profile
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let saved_profiles = self.cached_profiles.clone();
        let next_auto = compute_next_profile_name(
            &saved_profiles,
            self.active_profile.as_deref(),
            &self.recently_launched_profiles,
        );
        let mut launch_target: Option<Option<String>> = None;
        let mut refresh_profiles = false;

        let max_sz = modal_inner_max_size(ctx, Vec2::new(260.0, 180.0));
        let def_w = 370.0_f32.min(max_sz.x);

        egui::Window::new("Nhiều tài khoản LVZ (Multi-Account)")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(def_w)
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "Profile hiện tại: [{}] {}",
                            current_label,
                            if self.logged_name.is_empty() {
                                "(chưa đăng nhập)".to_string()
                            } else {
                                format!("— {}", self.logged_name)
                            }
                        ))
                        .strong(),
                    )
                    .wrap(),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Mỗi profile có SQLite & session riêng (~47 MB RAM/cửa sổ), chạy song song không đụng nhau.")
                            .size(11.5)
                            .color(t.text_muted),
                    )
                    .wrap(),
                );
                ui.add_space(10.0);

                let cta_w = ui.available_width().clamp(200.0, 340.0);
                if paint_gradient_cta_button(
                    ui,
                    &format!("+ Mở cửa sổ tài khoản mới ({next_auto})"),
                    Vec2::new(cta_w, 34.0),
                    CornerRadius::same(12),
                    &t,
                )
                .clicked()
                {
                    let debounced = self
                        .last_quick_launch
                        .is_some_and(|ts| ts.elapsed() < Duration::from_millis(1500));
                    if debounced {
                        self.account_launch_error = Some(
                            "Đang mở cửa sổ tài khoản mới, vui lòng đợi giây lát...".to_string(),
                        );
                    } else {
                        self.last_quick_launch = Some(Instant::now());
                        launch_target = Some(Some(next_auto.clone()));
                    }
                }

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Hoặc tên profile:");
                    let te = ui.add(
                        egui::TextEdit::singleline(&mut self.new_profile_input)
                            .interactive(self.lightbox.is_none())
                            .desired_width(150.0)
                            .hint_text("vd: acc2, work, shop"),
                    );
                    let submit_custom = ui.button("Mở").clicked()
                        || (te.has_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter)));
                    if submit_custom {
                        match validate_new_profile_input(
                            &self.new_profile_input,
                            self.active_profile.as_deref(),
                        ) {
                            Ok(clean) => {
                                self.account_launch_error = None;
                                launch_target = Some(Some(clean));
                            }
                            Err(msg) => {
                                self.account_launch_error = Some(msg);
                            }
                        }
                    }
                });

                ui.add_space(10.0);
                ui.separator();
                let _ = render_right_action_row(
                    ui,
                    22.0,
                    |ui| {
                        if ui.small_button("Làm mới").clicked() {
                            refresh_profiles = true;
                        }
                    },
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Các profile đã có trên máy:")
                                    .strong()
                                    .size(12.5),
                            )
                            .truncate(),
                        );
                    },
                );
                ui.add_space(4.0);

                let default_launching = self
                    .recently_launched_profiles
                    .get("default")
                    .is_some_and(|ts| ts.elapsed() < Duration::from_secs(5));
                let _ = render_right_action_row(
                    ui,
                    22.0,
                    |ui| {
                        if self.active_profile.is_none() {
                            ui.label(RichText::new("Đang mở").size(11.5).color(t.online_dot));
                        } else if default_launching {
                            ui.label(RichText::new("Đang mở...").size(11.5).color(t.text_muted));
                        } else if ui.small_button("Mở").clicked() {
                            launch_target = Some(None);
                        }
                    },
                    |ui| {
                        ui.add(egui::Label::new("• default (tài khoản chính)").truncate());
                    },
                );

                for p in &saved_profiles {
                    let key = p.to_ascii_lowercase();
                    let is_current = current_label.eq_ignore_ascii_case(p);
                    let is_launching = self
                        .recently_launched_profiles
                        .get(&key)
                        .is_some_and(|ts| ts.elapsed() < Duration::from_secs(5));
                    let _ = render_right_action_row(
                        ui,
                        22.0,
                        |ui| {
                            if is_current {
                                ui.label(RichText::new("Đang mở").size(11.5).color(t.online_dot));
                            } else if is_launching {
                                ui.label(RichText::new("Đang mở...").size(11.5).color(t.text_muted));
                            } else if ui.small_button("Mở").clicked() {
                                launch_target = Some(Some(p.clone()));
                            }
                        },
                        |ui| {
                            ui.add(egui::Label::new(format!("• {p}")).truncate());
                        },
                    );
                }

                if let Some(err) = &self.account_launch_error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                }
            });

        self.show_accounts_modal = open;
        if refresh_profiles {
            self.refresh_accounts_modal_cache();
        }
        if let Some(target) = launch_target {
            self.spawn_profile_instance(target.as_deref());
        }
    }

    fn render_update_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_update_modal;
        let t = self.theme.spec();
        let max_sz = modal_inner_max_size(ctx, Vec2::new(300.0, 240.0));
        let modal_w = 530.0_f32.min(max_sz.x);
        let modal_h = 440.0_f32.min(max_sz.y);

        let mut trigger_check = false;
        let mut trigger_download: Option<UpdateReleaseInfo> = None;
        let mut trigger_cancel = false;
        let mut trigger_install: Option<(PathBuf, String)> = None;
        let mut open_url: Option<String> = None;
        let mut close_clicked = false;

        egui::Window::new("Cập nhật LVZ")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .fixed_size(Vec2::new(modal_w, modal_h))
            .max_size(max_sz)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                let is_busy = matches!(
                    self.update_state,
                    UpdateUiState::Checking | UpdateUiState::Downloading { .. }
                );
                let _ = render_right_action_row(
                    ui,
                    28.0,
                    |ui| {
                        ui.add_enabled_ui(!is_busy, |ui| {
                            if paint_pill_button(
                                ui,
                                if matches!(self.update_state, UpdateUiState::Checking) {
                                    "Đang kiểm tra..."
                                } else {
                                    "Kiểm tra lại"
                                },
                                false,
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                trigger_check = true;
                            }
                        });
                    },
                    |ui| {
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("Phiên bản hiện tại: LVZ v{CURRENT_VERSION}"))
                                        .size(13.5)
                                        .strong()
                                        .color(t.text_primary),
                                )
                                .truncate(),
                            );
                            let sub_line = match &self.update_state {
                                UpdateUiState::Checking => {
                                    "Đang kiểm tra bản phát hành mới trên GitHub Releases..."
                                        .to_string()
                                }
                                UpdateUiState::UpToDate { checked_at } => {
                                    format!("Đã kiểm tra lúc {checked_at} — đang dùng bản mới nhất.")
                                }
                                UpdateUiState::Available => match &self.update_release {
                                    Some(r) => format!(
                                        "Phát hiện bản mới v{} sẵn sàng cập nhật.",
                                        r.version
                                    ),
                                    None => "Có bản cập nhật mới.".to_string(),
                                },
                                UpdateUiState::Downloading { downloaded, total } => format!(
                                    "Đang tải bộ cài: {} / {}",
                                    format_file_size(*downloaded),
                                    format_file_size(*total)
                                ),
                                UpdateUiState::ReadyToInstall { version, .. } => {
                                    format!("Đã tải xong bộ cài LVZ v{version}, sẵn sàng cài đặt.")
                                }
                                UpdateUiState::Error(_) => {
                                    "Kiểm tra hoặc tải cập nhật gặp sự cố.".to_string()
                                }
                                UpdateUiState::Idle => {
                                    "Tự động kiểm tra GitHub Releases khi mở ứng dụng.".to_string()
                                }
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(sub_line).size(11.5).color(t.text_muted),
                                )
                                .truncate(),
                            );
                        });
                    },
                );

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                let reserved_footer_h = match &self.update_state {
                    UpdateUiState::Downloading { .. } => 92.0,
                    UpdateUiState::ReadyToInstall { .. } => 96.0,
                    UpdateUiState::Error(_) => 94.0,
                    _ => 54.0,
                };
                let body_max_h = (ui.available_height() - reserved_footer_h).clamp(100.0, 265.0);

                if let Some(rel) = &self.update_release {
                    let meta_cr = CornerRadius::same(10);
                    Frame::new()
                        .fill(t.sidebar_item_selected)
                        .stroke(Stroke::new(1.0_f32, t.accent))
                        .corner_radius(meta_cr)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            let _ = render_right_action_row(
                                ui,
                                22.0,
                                |ui| {
                                    let badge = if rel.sha256_hex.is_some() {
                                        format!("{} • SHA-256", format_file_size(rel.asset_size))
                                    } else {
                                        format_file_size(rel.asset_size)
                                    };
                                    ui.label(
                                        RichText::new(badge).size(11.0).strong().color(t.accent),
                                    );
                                },
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&rel.title)
                                                .size(13.0)
                                                .strong()
                                                .color(t.text_primary),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            if !rel.published_at.is_empty() {
                                ui.label(
                                    RichText::new(format!(
                                        "Phát hành: {} • Gói: {}",
                                        rel.published_at, rel.asset_name
                                    ))
                                    .size(11.0)
                                    .color(t.text_muted),
                                );
                            }
                        });

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Nhật ký thay đổi (Changelog):")
                            .size(12.0)
                            .strong()
                            .color(t.text_primary),
                    );
                    ui.add_space(4.0);

                    let log_scroll_h = (body_max_h - 68.0).clamp(72.0, 195.0);
                    Frame::new()
                        .fill(t.input_bg)
                        .stroke(Stroke::new(1.0_f32, t.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ScrollArea::vertical()
                                .id_salt("lvz-update-changelog-scroll")
                                .max_height(log_scroll_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for line in &rel.changelog_lines {
                                        match line {
                                            ChangelogLine::Heading(h) => {
                                                ui.add_space(3.0);
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(h)
                                                            .size(12.5)
                                                            .strong()
                                                            .color(t.accent),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                            ChangelogLine::Bullet(b) => {
                                                ui.horizontal_top(|ui| {
                                                    ui.label(
                                                        RichText::new("•")
                                                            .size(12.0)
                                                            .strong()
                                                            .color(t.accent),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(b)
                                                                .size(12.0)
                                                                .color(t.text_primary),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                            }
                                            ChangelogLine::Text(s) => {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(s)
                                                            .size(11.5)
                                                            .color(t.text_muted),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                        }
                                    }
                                });
                        });
                } else {
                    Frame::new()
                        .fill(t.card_bg)
                        .stroke(Stroke::new(1.0_f32, t.border))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_min_height(body_max_h.min(130.0));
                            ui.vertical_centered(|ui| {
                                ui.add_space(16.0);
                                match &self.update_state {
                                    UpdateUiState::Checking => {
                                        ui.spinner();
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new("Đang kết nối GitHub Releases...")
                                                .size(12.5)
                                                .color(t.text_primary),
                                        );
                                    }
                                    UpdateUiState::UpToDate { checked_at } => {
                                        ui.label(
                                            RichText::new(format!(
                                                "✓ Bạn đang dùng phiên bản mới nhất (LVZ v{CURRENT_VERSION})"
                                            ))
                                            .size(13.5)
                                            .strong()
                                            .color(t.online_dot),
                                        );
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new(format!(
                                                "Kiểm tra gần nhất lúc {checked_at} tại github.com/xomno01/LVZ."
                                            ))
                                            .size(11.5)
                                            .color(t.text_muted),
                                        );
                                    }
                                    UpdateUiState::Error(_) => {
                                        ui.label(
                                            RichText::new("Không thể kiểm tra cập nhật lúc này.")
                                                .size(13.0)
                                                .strong()
                                                .color(t.error_fg),
                                        );
                                    }
                                    _ => {
                                        ui.label(
                                            RichText::new(
                                                "Bấm \"Kiểm tra lại\" để kiểm tra bản mới trên GitHub.",
                                            )
                                            .size(12.5)
                                            .color(t.text_muted),
                                        );
                                    }
                                }
                            });
                        });
                }

                if let UpdateUiState::Error(err_msg) = &self.update_state {
                    ui.add_space(6.0);
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(
                            t.error_fg.r(),
                            t.error_fg.g(),
                            t.error_fg.b(),
                            22,
                        ))
                        .stroke(Stroke::new(1.0_f32, t.error_fg))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(err_msg).size(11.5).color(t.error_fg),
                                )
                                .wrap(),
                            );
                        });
                }

                ui.add_space(8.0);
                match &self.update_state {
                    UpdateUiState::Downloading { downloaded, total } => {
                        let frac = if *total > 0 {
                            (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let pct = (frac * 100.0).round() as u32;
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .text(format!(
                                    "{}% ({} / {})",
                                    pct,
                                    format_file_size(*downloaded),
                                    format_file_size(*total)
                                ))
                                .animate(true),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            if paint_pill_button(
                                ui,
                                "Hủy tải",
                                false,
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                trigger_cancel = true;
                            }
                            if paint_pill_button(ui, "Đóng", false, CornerRadius::same(10), &t)
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                    }
                    UpdateUiState::ReadyToInstall {
                        installer_path,
                        version,
                        sha256_verified,
                    } => {
                        let note = match &self.update_install_mode {
                            InstallMode::Installed { .. } => {
                                if *sha256_verified {
                                    "✓ Đã xác thực SHA-256. App sẽ tự đóng, cập nhật êm và mở lại."
                                } else {
                                    "✓ Sẵn sàng cài đặt. App sẽ tự đóng, cập nhật và mở lại."
                                }
                            }
                            InstallMode::Portable => {
                                "Bản chạy rời (portable): bấm nút dưới để mở trình cài đặt LVZ."
                            }
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(note).size(11.5).color(t.online_dot),
                            )
                            .wrap(),
                        );
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            let cta_label = match &self.update_install_mode {
                                InstallMode::Installed { .. } => "Cài đặt & khởi động lại",
                                InstallMode::Portable => "Mở trình cài đặt",
                            };
                            if paint_gradient_cta_button(
                                ui,
                                cta_label,
                                Vec2::new(190.0, 32.0),
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                trigger_install = Some((installer_path.clone(), version.clone()));
                            }
                            if paint_pill_button(ui, "Để sau", false, CornerRadius::same(10), &t)
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                    }
                    _ => {
                        ui.horizontal_wrapped(|ui| {
                            if let Some(rel) = &self.update_release {
                                if paint_gradient_cta_button(
                                    ui,
                                    &format!("Cập nhật ngay (v{})", rel.version),
                                    Vec2::new(175.0, 32.0),
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                                {
                                    trigger_download = Some(rel.clone());
                                }
                                if paint_pill_button(
                                    ui,
                                    "Mở trên GitHub",
                                    false,
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                                {
                                    open_url = Some(rel.html_url.clone());
                                }
                            } else {
                                if matches!(self.update_state, UpdateUiState::Error(_))
                                    && paint_pill_button(
                                        ui,
                                        "Thử lại",
                                        false,
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                {
                                    trigger_check = true;
                                }
                                if paint_pill_button(
                                    ui,
                                    "Mở GitHub Releases",
                                    false,
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                                {
                                    open_url = Some(GITHUB_RELEASES_PAGE_URL.to_string());
                                }
                            }
                            if paint_pill_button(ui, "Đóng", false, CornerRadius::same(10), &t)
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                    }
                }
            });

        self.show_update_modal = open && !close_clicked;
        if trigger_check {
            self.update_state = UpdateUiState::Checking;
            let _ = self
                .worker
                .tx
                .send(UiCommand::CheckForUpdates { manual: true });
        }
        if let Some(rel) = trigger_download {
            self.update_state = UpdateUiState::Downloading {
                downloaded: 0,
                total: rel.asset_size,
            };
            let _ = self.worker.tx.send(UiCommand::DownloadUpdate {
                release: Box::new(rel),
            });
        }
        if trigger_cancel {
            let _ = self.worker.tx.send(UiCommand::CancelUpdateDownload);
        }
        if let Some(url) = open_url {
            self.open_external_url(&url);
        }
        if let Some((installer_path, _version)) = trigger_install {
            if let Ok(mut guard) = self.pending_update.lock() {
                *guard = Some(PendingUpdateLaunch {
                    installer_path,
                    install_mode: self.update_install_mode.clone(),
                    profile_name: self.active_profile.clone(),
                });
            }
            self.show_update_modal = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn next_ai_req_id(&mut self) -> u64 {
        let id = self.ai_next_req_id.max(1);
        self.ai_next_req_id = id.wrapping_add(1).max(1);
        id
    }

    fn trigger_ai_attachment_picker(&self, ctx: &egui::Context) {
        if self
            .open_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.open_dialog_in_flight);
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let _guard = AtomicFlagGuard(guard_flag);
            if let Some(path) = pick_ai_document_or_image_file() {
                let _ = tx.send(PickerResult::AiAttachmentPicked { path });
                ctx_clone.request_repaint();
            }
        });
    }

    fn trigger_ai_addon_exe_picker(&self, ctx: &egui::Context) {
        if self
            .open_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let guard_flag = Arc::clone(&self.open_dialog_in_flight);
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let _guard = AtomicFlagGuard(guard_flag);
            if let Some(path) = pick_ai_addon_exe_file() {
                let _ = tx.send(PickerResult::AiAddonExePicked { path });
                ctx_clone.request_repaint();
            }
        });
    }

    fn trigger_ai_save_file_dialog(&mut self, ctx: &egui::Context, default_name: &str, src_path: PathBuf) {
        if self
            .save_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.toast = Some(("Hộp thoại lưu tệp đang mở...".to_string(), false, Instant::now()));
            return;
        }
        let guard_flag = Arc::clone(&self.save_dialog_in_flight);
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        let name = default_name.to_string();
        std::thread::spawn(move || {
            let _guard = AtomicFlagGuard(guard_flag);
            let result = save_file_copy_dialog(&name, &src_path);
            let _ = tx.send(PickerResult::AiFileSaved { result });
            ctx_clone.request_repaint();
        });
    }

    fn trigger_zalo_conv_ai(&mut self, conv: &Conversation, mode: AiChatMode, target_lang: &str) {
        let req_id = self.next_ai_req_id();
        self.ai_mode = mode;
        self.ai_target_lang = target_lang.to_string();
        self.ai_active_req_id = Some(req_id);
        self.ai_status_line = format!("Đang phân tích hội thoại \"{}\"...", conv.name);
        self.select_conversation(AI_CONV_ID.to_string());
        let prompt = match mode {
            AiChatMode::SummarizeChat => {
                format!("Hãy tóm tắt đầy đủ các ý chính, đầu việc và kết luận quan trọng từ cuộc trò chuyện \"{}\".", conv.name)
            }
            _ => {
                format!("Hãy dịch rõ ràng nội dung cuộc trò chuyện \"{}\" sang {target_lang}, giữ nguyên tên người gửi và mốc thời gian.", conv.name)
            }
        };
        let _ = self.worker.tx.send(UiCommand::SendAiTask {
            req_id,
            mode,
            prompt,
            attachment_path: None,
            attachment_name: String::new(),
            target_lang: target_lang.to_string(),
            export_format: None,
            export_filename: None,
            zalo_conv_id: Some(conv.id.clone()),
            zalo_conv_title: conv.name.clone(),
        });
    }

    fn trigger_zalo_file_ai(&mut self, msg: &ChatMessage, action: AiFileAction) {
        let req_id = self.next_ai_req_id();
        let fname = extract_zalo_file_display_name(msg);
        let target_lang = if self.ai_target_lang.trim().is_empty() {
            "Tiếng Việt".to_string()
        } else {
            self.ai_target_lang.clone()
        };
        self.ai_mode = match action {
            AiFileAction::Summarize => AiChatMode::ReadFile,
            AiFileAction::Translate => AiChatMode::TranslateFile,
        };
        self.ai_active_req_id = Some(req_id);
        self.ai_status_line = format!("Đang tải tệp \"{fname}\" để AI xử lý...");
        self.select_conversation(AI_CONV_ID.to_string());
        let _ = self.worker.tx.send(UiCommand::AiAnalyzeRemoteZaloFile {
            req_id,
            url: msg.file_url.clone(),
            filename: fname,
            action,
            target_lang,
        });
    }

    fn send_ai_prompt_from_composer(&mut self) {
        if self.ai_active_req_id.is_some() {
            return;
        }
        let prompt = self.ai_draft.trim().to_string();
        let has_attachment = self.ai_attachment_path.is_some();
        if prompt.is_empty()
            && !(matches!(self.ai_mode, AiChatMode::ReadFile | AiChatMode::TranslateFile)
                && has_attachment)
        {
            self.toast = Some((
                "Hãy nhập yêu cầu hoặc đính kèm tệp để AI xử lý.".to_string(),
                true,
                Instant::now(),
            ));
            return;
        }
        if matches!(self.ai_mode, AiChatMode::ReadFile | AiChatMode::TranslateFile) && !has_attachment
        {
            self.toast = Some((
                "Chế độ đọc/dịch tệp cần chọn tệp đính kèm trước.".to_string(),
                true,
                Instant::now(),
            ));
            return;
        }
        let req_id = self.next_ai_req_id();
        let attachment_path = self.ai_attachment_path.take();
        let attachment_name = std::mem::take(&mut self.ai_attachment_name);
        self.ai_draft.clear();
        self.ai_active_req_id = Some(req_id);
        self.ai_status_line = "Đang gửi yêu cầu tới OpenAI...".to_string();
        let (export_format, export_filename) = if self.ai_mode == AiChatMode::CreateFile {
            let fname = self.ai_export_filename.trim();
            (
                Some(self.ai_export_format.clone()),
                if fname.is_empty() {
                    None
                } else {
                    Some(fname.to_string())
                },
            )
        } else {
            (None, None)
        };

        let _ = self.worker.tx.send(UiCommand::SendAiTask {
            req_id,
            mode: self.ai_mode,
            prompt,
            attachment_path,
            attachment_name,
            target_lang: self.ai_target_lang.clone(),
            export_format,
            export_filename,
            zalo_conv_id: None,
            zalo_conv_title: String::new(),
        });
    }

    fn ensure_local_ai_image_loaded(
        &mut self,
        ctx: &egui::Context,
        image_path: &str,
    ) -> Option<(TextureHandle, Vec2)> {
        let p = image_path.trim();
        if p.is_empty() {
            return None;
        }
        let key = format!("local://ai/{p}");
        if let Some(found) = self.media_textures.get(&key) {
            return Some(found.clone());
        }
        if self.failed_images.contains(&key) {
            return None;
        }
        let Ok(raw_bytes) = std::fs::read(p) else {
            self.record_failed_image(key, "Không đọc được file ảnh AI".to_string());
            return None;
        };
        let Ok(dyn_img) = image::load_from_memory(&raw_bytes) else {
            self.record_failed_image(key, "Dữ liệu ảnh AI không hợp lệ".to_string());
            return None;
        };
        let (pw, ph, rgba) = resize_media_rgba(dyn_img, 1024);
        let color_img = ColorImage::from_rgba_unmultiplied([pw, ph], &rgba);
        let tex = ctx.load_texture(format!("med:{key}"), color_img, TextureOptions::LINEAR);
        let sz = Vec2::new(pw as f32, ph as f32);
        self.media_textures.insert(key.clone(), (tex.clone(), sz));
        self.media_order.retain(|k| k != &key);
        self.media_order.push_back(key);
        while self.media_order.len() > MAX_MEDIA_CACHE {
            if let Some(old) = self.media_order.pop_front() {
                self.media_textures.remove(&old);
                self.requested_images.remove(&format!("m:{old}"));
            }
        }
        Some((tex, sz))
    }

    fn open_ai_image_in_lightbox(
        &mut self,
        ctx: &egui::Context,
        image_path: &str,
        title: &str,
    ) {
        let p = image_path.trim();
        if p.is_empty() {
            return;
        }
        let Ok(raw_bytes) = std::fs::read(p) else {
            self.toast = Some(("Không đọc được file ảnh để phóng to.".to_string(), true, Instant::now()));
            return;
        };
        let Ok(dyn_img) = image::load_from_memory(&raw_bytes) else {
            self.toast = Some(("File ảnh không đúng định dạng.".to_string(), true, Instant::now()));
            return;
        };
        let rgba8 = dyn_img.to_rgba8();
        let w = rgba8.width() as usize;
        let h = rgba8.height() as usize;
        let rgba_vec = rgba8.into_raw();
        let key = format!("local://ai/{p}");
        let color_img = ColorImage::from_rgba_unmultiplied([w, h], &rgba_vec);
        let tex = ctx.load_texture(format!("lb-ai:{key}"), color_img, TextureOptions::LINEAR);
        let size = Vec2::new(w as f32, h as f32);
        self.lightbox = Some(ImageLightboxState {
            items: vec![LightboxItem {
                conv_id: AI_CONV_ID.to_string(),
                msg_id: String::new(),
                thumb_url: key.clone(),
                file_url: key.clone(),
                title: title.to_string(),
                failed_urls: HashSet::new(),
            }],
            index: 0,
            active_url: key.clone(),
            tried_urls: HashSet::new(),
            loading: false,
            error: None,
            full_tex: Some(LightboxFullTex {
                url: key,
                tex,
                size,
                width: w,
                height: h,
                rgba: Arc::new(rgba_vec),
            }),
            zoom: 1.0,
            pan: Vec2::ZERO,
            status_note: None,
            wheel_accum: 0.0,
            last_wheel_zoom: None,
            took_focus: false,
            last_top_bar_rect: Rect::NOTHING,
            last_view_rect: Rect::NOTHING,
            last_img_rect: None,
            last_card_rect: None,
        });
    }

    fn render_ai_workspace_pane(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, t: ThemeSpec) {
        if !self.any_modal_open() {
            let dropped: Option<PathBuf> = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|df| df.path.clone())
                    .find(|p| p.is_file())
            });
            if let Some(path) = dropped {
                let fname = path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "file".to_string());
                self.ai_attachment_name = fname.clone();
                self.ai_attachment_path = Some(path);
                if !matches!(self.ai_mode, AiChatMode::ReadFile | AiChatMode::TranslateFile) {
                    self.ai_mode = AiChatMode::ReadFile;
                }
                self.toast = Some((format!("Đã đính kèm cho AI: {fname}"), false, Instant::now()));
            }
        }

        // Top warning banner when add-on not installed, disabled, or missing API key
        if !self.ai_addon_available
            || !self.ai_settings.enabled
            || self.ai_settings.api_key.trim().is_empty()
        {
            Frame::new()
                .fill(t.card_bg)
                .stroke(Stroke::new(1.0_f32, t.accent))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(14, 10))
                .outer_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    let (banner_title, banner_desc, btn_txt) = if !self.ai_addon_available {
                        (
                            "Gói Trợ lý AI OpenAI (tùy chọn) chưa được cài đặt",
                            "LVZ-AI.exe không gộp vào LVZ.exe để giữ bản cài đặt gọn nhẹ. Tải thêm từ GitHub Releases hoặc chọn file có sẵn.",
                            "Cài đặt / Tải gói AI...",
                        )
                    } else if !self.ai_settings.enabled {
                        (
                            "Trợ lý AI đang tạm tắt",
                            "Bạn có thể bật lại bất kỳ lúc nào trong Cài đặt AI.",
                            "Bật & Cấu hình AI...",
                        )
                    } else {
                        (
                            "Chưa nhập API Key OpenAI",
                            "Nhập API key & Base URL trong Cài đặt AI (được mã hóa an toàn bằng Windows DPAPI).",
                            "Nhập API Key...",
                        )
                    };
                    let _ = render_right_action_row(
                        ui,
                        32.0,
                        |ui| {
                            if paint_gradient_cta_button(
                                ui,
                                btn_txt,
                                Vec2::new(150.0, 30.0),
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                self.ai_draft_settings = self.ai_settings.clone();
                                self.show_ai_modal = true;
                            }
                        },
                        |ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(banner_title).size(12.5).strong().color(t.text_primary));
                                ui.label(RichText::new(banner_desc).size(11.5).color(t.text_muted));
                            });
                        },
                    );
                });
        }

        let mut open_lightbox_img: Option<(String, String)> = None;
        let mut save_file_req: Option<(String, PathBuf)> = None;
        let mut send_zalo_req: Option<(PathBuf, String, bool)> = None;
        let mut open_external_link: Option<String> = None;
        let mut starter_click: Option<(AiChatMode, &str)> = None;

        let extra_row_h = if matches!(
            self.ai_mode,
            AiChatMode::TranslateFile | AiChatMode::CreateFile | AiChatMode::ReadFile | AiChatMode::Chat
        ) {
            34.0
        } else {
            0.0
        };
        let attach_h = if self.ai_attachment_path.is_some() { 26.0 } else { 0.0 };
        let status_h = if self.ai_active_req_id.is_some() && !self.ai_status_line.is_empty() {
            24.0
        } else {
            0.0
        };
        let dock_est_h = 148.0 + extra_row_h + attach_h + status_h;
        let msg_area_h = (ui.available_height() - dock_est_h).max(160.0);

        ScrollArea::vertical()
            .id_salt("ai-msg-scroll")
            .max_height(msg_area_h)
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(10.0);
                if self.ai_messages.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(20.0);
                        let card_cr = CornerRadius::same(16);
                        let outer_r = ui.available_rect_before_wrap();
                        let card_w = outer_r.width().clamp(240.0, 540.0);
                        ui.allocate_ui(Vec2::new(card_w, 0.0), |ui| {
                            let border_slot = ui.painter().add(Shape::Noop);
                            let card_inner = Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .corner_radius(card_cr)
                                .inner_margin(Margin::same(18))
                                .show(ui, |ui| {
                                    ui.vertical_centered(|ui| {
                                        ui.label(
                                            RichText::new("✨ Trợ lý AI OpenAI cho LVZ")
                                                .size(17.0)
                                                .strong()
                                                .color(t.text_primary),
                                        );
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new(format!(
                                                "Model: {} • Giao thức: {} • Mã hóa API key bằng DPAPI",
                                                self.ai_settings.model, self.ai_settings.wire_api
                                            ))
                                            .size(11.5)
                                            .color(t.text_muted),
                                        );
                                        ui.add_space(12.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                            for (mode, label, sample_prompt) in [
                                                (
                                                    AiChatMode::WebSearch,
                                                    "🔎 Tìm thông tin Web mới nhất",
                                                    "Tìm giúp tôi thông tin mới nhất hôm nay về giá vàng SJC và tỷ giá USD/VND tại Việt Nam.",
                                                ),
                                                (
                                                    AiChatMode::GenerateImage,
                                                    "🎨 Tạo ảnh AI sắc nét",
                                                    "Tạo một bức ảnh minh họa bàn làm việc công nghệ ban đêm phong cách cyberpunk ánh tím xanh, độ chi tiết cao.",
                                                ),
                                                (
                                                    AiChatMode::CreateFile,
                                                    "📄 Tạo & Xuất file Word/PDF",
                                                    "Lập một bản kế hoạch triển khai dự án phần mềm 4 tuần gồm mục tiêu, mốc tiến độ và bảng phân công nhiệm vụ.",
                                                ),
                                            ] {
                                                if paint_pill_button(
                                                    ui,
                                                    label,
                                                    false,
                                                    CornerRadius::same(10),
                                                    &t,
                                                )
                                                .clicked()
                                                {
                                                    starter_click = Some((mode, sample_prompt));
                                                }
                                            }
                                        });
                                        ui.add_space(10.0);
                                        ui.label(
                                            RichText::new("Mẹo: Kéo thả tệp PDF, DOCX, XLSX, PPTX, TXT hoặc ảnh PNG/JPG trực tiếp vào cửa sổ này để đọc, tóm tắt hoặc dịch.")
                                                .size(11.5)
                                                .color(t.text_muted),
                                        );
                                    });
                                });
                            let r = card_inner.response.rect;
                            let grad_stops = ai_gradient_border_stops(t);
                            paint_soft_shadow(ui.painter(), r, card_cr, t.shadow_color, 14, [0, 4]);
                            let mut shapes = rounded_gradient_shapes(
                                r,
                                card_cr,
                                &grad_stops,
                                GradientAxis::Diagonal,
                                None,
                            );
                            shapes.push(Shape::rect_filled(
                                r.shrink(2.0),
                                CornerRadius::same(14),
                                t.card_bg,
                            ));
                            ui.painter().set(border_slot, Shape::Vec(shapes));
                        });
                    });
                } else {
                    let count = self.ai_messages.len();
                    for idx in 0..count {
                        let rec = self.ai_messages[idx].clone();
                        self.render_ai_message_card(
                            ctx,
                            ui,
                            &rec,
                            t,
                            &mut open_lightbox_img,
                            &mut save_file_req,
                            &mut send_zalo_req,
                            &mut open_external_link,
                        );
                    }
                }
                ui.add_space(8.0);
            });

        if let Some((mode, sample)) = starter_click {
            self.ai_mode = mode;
            self.ai_draft = sample.to_string();
        }
        if let Some((path, title)) = open_lightbox_img {
            self.open_ai_image_in_lightbox(ctx, &path, &title);
        }
        if let Some((name, path)) = save_file_req {
            self.trigger_ai_save_file_dialog(ctx, &name, path);
        }
        if let Some((path, filename, is_image)) = send_zalo_req {
            self.ai_send_modal = Some(AiSendToZaloModal {
                path,
                filename,
                is_image,
                filter: String::new(),
            });
        }
        if let Some(url) = open_external_link {
            self.open_external_url(&url);
        }

        // Floating Elevated AI Composer Dock
        Frame::new()
            .fill(Color32::TRANSPARENT)
            .inner_margin(Margin::symmetric(16, 8))
            .show(ui, |ui| {
                let dock_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 16 });
                let dock_slot = ui.painter().add(Shape::Noop);
                let dock_resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(dock_cr)
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        // Row 1: Mode pills + Clear history button
                        let pill_r = CornerRadius::same(10);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                            for mode in [
                                AiChatMode::Chat,
                                AiChatMode::WebSearch,
                                AiChatMode::GenerateImage,
                                AiChatMode::ReadFile,
                                AiChatMode::TranslateFile,
                                AiChatMode::CreateFile,
                            ] {
                                if paint_pill_button(
                                    ui,
                                    mode.display_label(),
                                    self.ai_mode == mode,
                                    pill_r,
                                    &t,
                                )
                                .clicked()
                                {
                                    self.ai_mode = mode;
                                }
                            }
                            if !self.ai_messages.is_empty()
                                && paint_pill_button(ui, "Xóa lịch sử", false, pill_r, &t)
                                    .on_hover_text("Xóa toàn bộ lịch sử trò chuyện AI cục bộ")
                                    .clicked()
                            {
                                let _ = self.worker.tx.send(UiCommand::ClearAiHistory);
                            }
                        });

                        ui.add_space(6.0);

                        // Row 2: Contextual controls (attach file, target language, export format/name)
                        if matches!(
                            self.ai_mode,
                            AiChatMode::Chat
                                | AiChatMode::ReadFile
                                | AiChatMode::TranslateFile
                                | AiChatMode::CreateFile
                        ) {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                if matches!(
                                    self.ai_mode,
                                    AiChatMode::Chat | AiChatMode::ReadFile | AiChatMode::TranslateFile
                                ) && paint_pill_button(
                                    ui,
                                    "Đính kèm PDF/DOCX/Ảnh...",
                                    self.ai_attachment_path.is_some(),
                                    pill_r,
                                    &t,
                                )
                                .clicked()
                                {
                                    self.trigger_ai_attachment_picker(ctx);
                                }
                                if self.ai_mode == AiChatMode::TranslateFile {
                                    ui.label(
                                        RichText::new("Dịch sang:")
                                            .size(11.5)
                                            .color(t.text_muted),
                                    );
                                    for lang in ["Tiếng Việt", "English", "日本語", "한국어", "中文"] {
                                        if paint_pill_button(
                                            ui,
                                            lang,
                                            self.ai_target_lang == lang,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            self.ai_target_lang = lang.to_string();
                                        }
                                    }
                                }
                                if self.ai_mode == AiChatMode::CreateFile {
                                    ui.label(
                                        RichText::new("Định dạng:")
                                            .size(11.5)
                                            .color(t.text_muted),
                                    );
                                    for fmt in ["docx", "pdf", "csv", "json", "md", "txt", "html"] {
                                        if paint_pill_button(
                                            ui,
                                            &fmt.to_uppercase(),
                                            self.ai_export_format == fmt,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            self.ai_export_format = fmt.to_string();
                                        }
                                    }
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.ai_export_filename)
                                            .hint_text("Tên file (tùy chọn)")
                                            .desired_width(130.0),
                                    );
                                }
                            });
                            ui.add_space(4.0);
                        }

                        if self.ai_attachment_path.is_some() {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("📎 Đính kèm: {}", self.ai_attachment_name))
                                        .size(11.5)
                                        .strong()
                                        .color(t.accent),
                                );
                                if ui.small_button("× Bỏ đính kèm").clicked() {
                                    self.ai_attachment_path = None;
                                    self.ai_attachment_name.clear();
                                }
                            });
                            ui.add_space(4.0);
                        }

                        if let Some(req_id) = self.ai_active_req_id {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                let msg = if self.ai_status_line.is_empty() {
                                    "AI đang xử lý..."
                                } else {
                                    self.ai_status_line.as_str()
                                };
                                ui.label(RichText::new(msg).size(11.5).color(t.accent));
                                if ui.small_button("Dừng").clicked() {
                                    let _ = self.worker.tx.send(UiCommand::CancelAiTask { req_id });
                                }
                            });
                            ui.add_space(4.0);
                        }

                        // Input row + Send button
                        let draft_id = egui::Id::new("lvz-ai-prompt-draft");
                        let draft_focused = ctx.memory(|m| m.focused()) == Some(draft_id);
                        let enter_pressed = draft_focused
                            && !self.ime_composing
                            && self.ai_active_req_id.is_none()
                            && ctx.input_mut(|i| {
                                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            });
                        if enter_pressed {
                            self.send_ai_prompt_from_composer();
                        }

                        let row_w = ui.available_width().max(160.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(row_w, 48.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                if let Some(req_id) = self.ai_active_req_id {
                                    if paint_pill_button(
                                        ui,
                                        "Dừng AI",
                                        true,
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        let _ = self.worker.tx.send(UiCommand::CancelAiTask { req_id });
                                    }
                                } else if paint_gradient_cta_button(
                                    ui,
                                    "Gửi AI",
                                    Vec2::new(82.0, 42.0),
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .clicked()
                                {
                                    self.send_ai_prompt_from_composer();
                                }

                                let input_w = (ui.available_width() - 6.0).max(80.0);
                                let hint = match self.ai_mode {
                                    AiChatMode::Chat => "Hỏi Trợ lý AI bất cứ điều gì... (Enter gửi • Shift+Enter xuống dòng)",
                                    AiChatMode::WebSearch => "Nhập chủ đề cần tìm thông tin trực tiếp trên Web...",
                                    AiChatMode::GenerateImage => "Mô tả chi tiết hình ảnh bạn muốn AI vẽ/tạo...",
                                    AiChatMode::ReadFile => "Đính kèm PDF/DOCX/XLSX/TXT/ảnh rồi nhập câu hỏi (hoặc để trống để tóm tắt)...",
                                    AiChatMode::TranslateFile => "Đính kèm PDF/DOCX/TXT rồi nhập hướng dẫn dịch thêm (hoặc để trống để dịch toàn bộ)...",
                                    AiChatMode::CreateFile => "Mô tả nội dung file bạn muốn AI soạn thảo & xuất...",
                                    _ => "Nhập yêu cầu cho AI...",
                                };
                                Frame::new()
                                    .fill(t.input_bg)
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if draft_focused { t.accent } else { t.border },
                                    ))
                                    .corner_radius(CornerRadius::same(12))
                                    .inner_margin(Margin::symmetric(10, 6))
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::TextEdit::multiline(&mut self.ai_draft)
                                                .id(draft_id)
                                                .frame(false)
                                                .hint_text(hint)
                                                .desired_rows(2)
                                                .desired_width((input_w - 22.0).max(64.0)),
                                        );
                                    });
                            },
                        );
                    });
                paint_elevated_card_bg(
                    ui.painter(),
                    dock_slot,
                    dock_resp.response.rect,
                    dock_cr,
                    t.surface_glass,
                    Stroke::new(1.0_f32, t.border),
                    Some((t.shadow_color, 14, [0, 3])),
                );
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn render_ai_message_card(
        &mut self,
        ctx: &egui::Context,
        ui: &mut egui::Ui,
        rec: &AiMessageRecord,
        t: ThemeSpec,
        open_lightbox_img: &mut Option<(String, String)>,
        save_file_req: &mut Option<(String, PathBuf)>,
        send_zalo_req: &mut Option<(PathBuf, String, bool)>,
        open_external_link: &mut Option<String>,
    ) {
        let is_user = rec.role == "user";
        let avail_w = ui.available_width().max(180.0);
        let bubble_max_w = (avail_w * 0.80).clamp(160.0, 680.0);
        let bubble_cr = CornerRadius {
            nw: 14,
            ne: 14,
            sw: if is_user { 14 } else { 5 },
            se: if is_user { 5 } else { 14 },
        };
        let layout = if is_user {
            Layout::right_to_left(Align::Min)
        } else {
            Layout::left_to_right(Align::Min)
        };

        let cached_ai_img = if !is_user && !rec.image_path.trim().is_empty() {
            self.ensure_local_ai_image_loaded(ctx, &rec.image_path)
        } else {
            None
        };

        ui.with_layout(layout, |ui| {
            ui.set_max_width(avail_w);
            ui.add_space(if is_user { 12.0 } else { 14.0 });
            let bg_slot = ui.painter().add(Shape::Noop);
            let frame_resp = Frame::new()
                .fill(Color32::TRANSPARENT)
                .corner_radius(bubble_cr)
                .inner_margin(Margin::symmetric(13, 10))
                .show(ui, |ui| {
                    ui.set_max_width(bubble_max_w);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        // Top metadata line: AI/User + Mode badge + time
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
                            let sender_lbl = if is_user { "Bạn" } else { "✨ Trợ lý AI" };
                            ui.label(
                                RichText::new(sender_lbl)
                                    .size(11.5)
                                    .strong()
                                    .color(if is_user { t.self_bubble_meta } else { t.accent }),
                            );
                            if !rec.mode.is_empty() {
                                ui.label(
                                    RichText::new(format!("[{}]", ai_mode_badge_label(&rec.mode)))
                                        .size(10.5)
                                        .color(t.text_muted),
                                );
                            }
                            if rec.streaming {
                                ui.spinner();
                                ui.label(RichText::new("Đang tạo phản hồi...").size(10.5).color(t.accent));
                            }
                        });

                        if !rec.attachment_name.is_empty() {
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(format!("📎 Tệp đính kèm: {}", rec.attachment_name))
                                    .size(11.5)
                                    .color(t.accent),
                            );
                        }

                        if !rec.content.trim().is_empty() {
                            ui.add_space(4.0);
                            let text_col = if rec.is_error {
                                t.error_fg
                            } else if is_user {
                                t.self_bubble_text
                            } else {
                                t.peer_bubble_text
                            };
                            self.render_rich_text_block(
                                ctx,
                                ui,
                                &rec.content,
                                13.5,
                                text_col,
                                t.accent,
                            );
                        }

                        // Inline Generated Image
                        if let Some((tex, sz)) = cached_ai_img {
                            ui.add_space(8.0);
                            let max_img_w = 320.0_f32.min((bubble_max_w - 26.0).max(120.0));
                            let scale = (max_img_w / sz.x.max(1.0)).min(1.0);
                            let img_resp = ui
                                .add(
                                    egui::Image::new((tex.id(), sz * scale))
                                        .sense(Sense::click()),
                                )
                                .on_hover_text("Nhấp để xem phóng to trong trình xem ảnh LVZ");
                            if img_resp.clicked() {
                                *open_lightbox_img =
                                    Some((rec.image_path.clone(), "Ảnh do AI tạo".to_string()));
                            }
                            ui.add_space(6.0);
                            let img_pb = PathBuf::from(&rec.image_path);
                            let fname = img_pb
                                .file_name()
                                .map(|s| s.to_string_lossy().to_string())
                                .unwrap_or_else(|| "ai_generated.png".to_string());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                if paint_pill_button(ui, "Phóng to", false, CornerRadius::same(8), &t)
                                    .clicked()
                                {
                                    *open_lightbox_img =
                                        Some((rec.image_path.clone(), "Ảnh do AI tạo".to_string()));
                                }
                                if paint_pill_button(ui, "Lưu PNG...", false, CornerRadius::same(8), &t)
                                    .clicked()
                                {
                                    *save_file_req = Some((fname.clone(), img_pb.clone()));
                                }
                                if paint_gradient_cta_button(
                                    ui,
                                    "Gửi sang Zalo...",
                                    Vec2::new(118.0, 26.0),
                                    CornerRadius::same(8),
                                    &t,
                                )
                                .clicked()
                                {
                                    *send_zalo_req = Some((img_pb, fname, true));
                                }
                            });
                        }

                        // Created / Exported File Card
                        if !rec.file_path.trim().is_empty() {
                            ui.add_space(8.0);
                            let fp = PathBuf::from(&rec.file_path);
                            let fname = if rec.file_name.trim().is_empty() {
                                fp.file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_else(|| "output.txt".to_string())
                            } else {
                                rec.file_name.clone()
                            };
                            Frame::new()
                                .fill(t.input_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "📄 {} ({})",
                                            fname,
                                            format_file_size(rec.file_size)
                                        ))
                                        .size(12.5)
                                        .strong()
                                        .color(t.text_primary),
                                    );
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                        if paint_pill_button(
                                            ui,
                                            "Lưu file...",
                                            false,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            *save_file_req = Some((fname.clone(), fp.clone()));
                                        }
                                        if fp.is_file()
                                            && paint_pill_button(
                                                ui,
                                                "Mở thư mục",
                                                false,
                                                CornerRadius::same(8),
                                                &t,
                                            )
                                            .clicked()
                                        {
                                            let _ = std::process::Command::new("explorer")
                                                .arg(format!("/select,{}", fp.display()))
                                                .spawn();
                                        }
                                        if fp.is_file()
                                            && paint_gradient_cta_button(
                                                ui,
                                                "Gửi sang Zalo...",
                                                Vec2::new(118.0, 26.0),
                                                CornerRadius::same(8),
                                                &t,
                                            )
                                            .clicked()
                                        {
                                            *send_zalo_req = Some((fp, fname, false));
                                        }
                                    });
                                });
                        }

                        // Clickable Web Search Citations
                        if !rec.citations.is_empty() {
                            ui.add_space(6.0);
                            Frame::new()
                                .fill(t.quote_bg)
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("Nguồn tham khảo Web:")
                                            .size(11.0)
                                            .strong()
                                            .color(t.text_muted),
                                    );
                                    for c in &rec.citations {
                                        if is_safe_http_url(&c.url) {
                                            let lbl = clamp_ui_text(&c.title, 60);
                                            let resp = ui
                                                .add(
                                                    egui::Label::new(
                                                        RichText::new(format!("🔗 {lbl}"))
                                                            .size(11.5)
                                                            .color(t.accent)
                                                            .underline(),
                                                    )
                                                    .truncate()
                                                    .sense(Sense::click()),
                                                )
                                                .on_hover_text(&c.url);
                                            if resp.clicked() {
                                                *open_external_link = Some(c.url.clone());
                                            }
                                        }
                                    }
                                });
                        }

                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format_ts(rec.timestamp_ms))
                                    .size(10.5)
                                    .color(t.text_muted),
                            );
                            if !rec.content.trim().is_empty()
                                && paint_ghost_chip(ui, "Chép", t.text_muted, t.sidebar_item_hover, 6)
                                    .clicked()
                            {
                                ctx.copy_text(rec.content.clone());
                            }
                        });
                    });
                });

            let rect = frame_resp.response.rect;
            if is_user && t.has_gradients {
                paint_gradient_card_bg(
                    ui.painter(),
                    bg_slot,
                    rect,
                    bubble_cr,
                    &t.self_bubble_stops(),
                    GradientAxis::Diagonal,
                    Some(Stroke::new(1.0_f32, t.self_bubble_border)),
                    Some((t.shadow_color, 10, [0, 2])),
                );
            } else {
                let border_col = if rec.is_error {
                    t.error_fg
                } else {
                    t.peer_bubble_border
                };
                paint_elevated_card_bg(
                    ui.painter(),
                    bg_slot,
                    rect,
                    bubble_cr,
                    t.peer_bubble_bg,
                    Stroke::new(1.0_f32, border_col),
                    Some((t.shadow_color, 10, [0, 2])),
                );
                if !is_user && !rec.is_error && t.has_gradients {
                    let strip = Rect::from_min_size(
                        Pos2::new(rect.left() + 14.0, rect.top() + 1.0),
                        Vec2::new((rect.width() - 28.0).max(0.0), 2.0),
                    );
                    if strip.width() > 4.0 {
                        paint_rounded_gradient(
                            ui.painter(),
                            strip,
                            CornerRadius::same(1),
                            &ai_gradient_border_stops(t),
                            GradientAxis::Horizontal,
                            None,
                        );
                    }
                }
            }
        });
        ui.add_space(6.0);
    }

    fn render_ai_send_modal(&mut self, ctx: &egui::Context) {
        let Some(mut modal) = self.ai_send_modal.take() else {
            return;
        };
        let t = self.theme.spec();
        let max_sz = modal_inner_max_size(ctx, Vec2::new(280.0, 220.0));
        let modal_w = 430.0_f32.min(max_sz.x);
        let modal_h = 420.0_f32.min(max_sz.y);

        let mut open = true;
        let mut chosen_conv: Option<Conversation> = None;
        egui::Window::new(format!("Gửi \"{}\" sang Zalo", clamp_ui_text(&modal.filename, 28)))
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .fixed_size(Vec2::new(modal_w, modal_h))
            .max_size(max_sz)
            .constrain_to(ctx.screen_rect())
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut modal.filter)
                        .id(egui::Id::new("lvz_ai_conv_filter_input"))
                        .hint_text("Tìm nhanh tên bạn bè / nhóm nhận...")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(6.0);
                let q = modal.filter.trim().to_lowercase();
                let list_h = (modal_h - 90.0).max(120.0);
                ScrollArea::vertical()
                    .id_salt("ai-send-zalo-list")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for c in &self.conversations {
                            if !q.is_empty() && !c.name.to_lowercase().contains(&q) {
                                continue;
                            }
                            if paint_popup_menu_item(ui, &c.name, &t).clicked() {
                                chosen_conv = Some(c.clone());
                            }
                        }
                    });
            });

        if let Some(conv) = chosen_conv {
            if modal.is_image {
                let path = modal.path;
                let fname = modal.filename;
                match std::fs::read(&path).and_then(|bytes| {
                    let img = image::load_from_memory(&bytes)
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    Ok((bytes, img.width(), img.height()))
                }) {
                    Ok((bytes, w, h)) => {
                        let _ = self.worker.tx.send(UiCommand::SendPhotoBytes {
                            conv_id: conv.id.clone(),
                            peer_id: conv.peer_id,
                            is_group: conv.is_group,
                            filename: fname,
                            bytes,
                            width: w,
                            height: h,
                            caption: String::new(),
                        });
                        self.toast = Some((
                            format!("Đã gửi ảnh AI sang \"{}\"", conv.name),
                            false,
                            Instant::now(),
                        ));
                    }
                    Err(e) => {
                        self.toast = Some((
                            format!("Không đọc được ảnh AI để gửi: {e}"),
                            true,
                            Instant::now(),
                        ));
                    }
                }
            } else {
                let _ = self.worker.tx.send(UiCommand::SendFilePath {
                    conv_id: conv.id.clone(),
                    peer_id: conv.peer_id,
                    is_group: conv.is_group,
                    path: modal.path,
                });
                self.toast = Some((
                    format!("Đã gửi tệp \"{}\" sang \"{}\"", modal.filename, conv.name),
                    false,
                    Instant::now(),
                ));
            }
            return;
        }

        if open {
            self.ai_send_modal = Some(modal);
        }
    }

    fn render_ai_setup_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_ai_modal;
        let t = self.theme.spec();
        let max_sz = modal_inner_max_size(ctx, Vec2::new(300.0, 240.0));
        let modal_w = 560.0_f32.min((max_sz.x - 12.0).max(260.0));
        let modal_h = 420.0_f32.min((max_sz.y - 24.0).max(190.0));

        let mut close_clicked = false;
        let mut dismiss_clicked = false;
        let mut download_clicked = false;
        let mut cancel_dl_clicked = false;
        let mut check_addon_clicked = false;
        let mut use_adjacent_clicked = false;
        let mut browse_exe_clicked = false;
        let mut save_settings_clicked = false;
        let mut fetch_models_clicked = false;
        let mut toggle_enabled: Option<bool> = None;

        egui::Window::new("Trợ lý AI OpenAI (Tùy chọn mở rộng)")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(Vec2::new(modal_w, modal_h))
            .max_size(max_sz)
            .constrain_to(ctx.screen_rect())
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_min_width(modal_w.min(540.0));
                ScrollArea::vertical()
                    .id_salt("lvz-ai-setup-scroll")
                    .max_height((modal_h - 8.0).max(160.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        // Explicit Optional / Unbundled Notice Card
                        Frame::new()
                            .fill(t.input_bg)
                            .stroke(Stroke::new(1.0_f32, t.accent))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("Gói mở rộng tùy chọn — KHÔNG gộp vào LVZ.exe / LVZ-Setup")
                                        .size(13.0)
                                        .strong()
                                        .color(t.accent),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("Tính năng AI OpenAI chạy bằng gói phụ LVZ-AI.exe tách rời khỏi bản phát hành chính để giữ LVZ luôn nhẹ. Nếu không cần hoặc bấm Bỏ qua, mọi chức năng Zalo (nhắn tin, gọi điện, đồng bộ) vẫn hoạt động bình thường.")
                                        .size(11.5)
                                        .color(t.text_primary),
                                );
                            });

                        ui.add_space(10.0);

                        // Add-on Install / Status Section
                        Frame::new()
                            .fill(t.card_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("1. Trạng thái gói mở rộng LVZ-AI.exe:")
                                            .size(12.5)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    if self.ai_addon_available {
                                        let ver = if self.ai_settings.installed_version.trim().is_empty() {
                                            "Đã cài".to_string()
                                        } else {
                                            format!("Đã cài v{}", self.ai_settings.installed_version)
                                        };
                                        ui.label(
                                            RichText::new(format!("• {ver}"))
                                                .size(12.0)
                                                .strong()
                                                .color(t.online_dot),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("• Chưa cài (Tùy chọn)")
                                                .size(12.0)
                                                .strong()
                                                .color(t.warn_fg),
                                        );
                                    }
                                });

                                if let Some(path) = &self.ai_addon_path {
                                    ui.label(
                                        RichText::new(format!("Đường dẫn: {}", path.display()))
                                            .size(11.0)
                                            .color(t.text_muted),
                                    );
                                }

                                if let Some((dl, total)) = self.ai_addon_downloading {
                                    ui.add_space(6.0);
                                    let frac = if total > 0 {
                                        (dl as f32 / total as f32).clamp(0.0, 1.0)
                                    } else {
                                        0.0
                                    };
                                    ui.add(
                                        egui::ProgressBar::new(frac).text(format!(
                                            "Đang tải LVZ-AI: {} / {}",
                                            format_file_size(dl),
                                            format_file_size(total)
                                        )),
                                    );
                                    ui.add_space(4.0);
                                    if paint_pill_button(ui, "Hủy tải", false, CornerRadius::same(8), &t)
                                        .clicked()
                                    {
                                        cancel_dl_clicked = true;
                                    }
                                } else {
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        let dl_label = if let Some(asset) = &self.ai_addon_asset {
                                            format!(
                                                "Tải & Cài LVZ-AI v{} ({})",
                                                asset.version,
                                                format_file_size(asset.asset_size)
                                            )
                                        } else if self.ai_addon_available {
                                            "Cập nhật lại LVZ-AI từ GitHub".to_string()
                                        } else {
                                            "Tải & Cài đặt Gói AI từ GitHub".to_string()
                                        };
                                        if paint_gradient_cta_button(
                                            ui,
                                            &dl_label,
                                            Vec2::new(190.0, 30.0),
                                            CornerRadius::same(10),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            download_clicked = true;
                                        }
                                        if let Some(_adj) = &self.ai_adjacent_path {
                                            if !self.ai_addon_available
                                                && paint_pill_button(
                                                    ui,
                                                    "Dùng LVZ-AI.exe cạnh app",
                                                    false,
                                                    CornerRadius::same(8),
                                                    &t,
                                                )
                                                .clicked()
                                            {
                                                use_adjacent_clicked = true;
                                            }
                                        }
                                        if paint_pill_button(
                                            ui,
                                            "Chọn file LVZ-AI.exe...",
                                            false,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            browse_exe_clicked = true;
                                        }
                                        if paint_pill_button(
                                            ui,
                                            if self.ai_addon_checking {
                                                "Đang kiểm tra..."
                                            } else {
                                                "Kiểm tra bản gói"
                                            },
                                            false,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                            && !self.ai_addon_checking
                                        {
                                            check_addon_clicked = true;
                                        }
                                    });
                                }

                                if let Some(err) = &self.ai_addon_dl_error {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                                }

                                ui.add_space(6.0);
                                let mut en = self.ai_draft_settings.enabled;
                                if ui
                                    .checkbox(&mut en, "Bật khung Trợ lý AI ở đầu danh sách hội thoại")
                                    .changed()
                                {
                                    self.ai_draft_settings.enabled = en;
                                    toggle_enabled = Some(en);
                                }
                            });

                        ui.add_space(10.0);

                        // OpenAI Connection Settings Section
                        Frame::new()
                            .fill(t.card_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("2. Kết nối OpenAI API & Chức năng:")
                                        .size(12.5)
                                        .strong()
                                        .color(t.text_primary),
                                );
                                ui.add_space(6.0);

                                ui.label(RichText::new("Base URL:").size(11.5).color(t.text_muted));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.ai_draft_settings.base_url)
                                        .hint_text("https://api.openai.com/v1")
                                        .desired_width(ui.available_width()),
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                                    let presets = [
                                        (
                                            "Hydrogen Medium (Mặc định)",
                                            "",
                                            "responses",
                                            DEFAULT_AI_MODEL,
                                        ),
                                        (
                                            "Google Gemini (v1beta)",
                                            "https://generativelanguage.googleapis.com/v1beta",
                                            "gemini",
                                            "gemini-2.5-flash",
                                        ),
                                        (
                                            "OpenAI chính chủ",
                                            "https://api.openai.com/v1",
                                            "responses",
                                            "gpt-4.1",
                                        ),
                                        (
                                            "OpenRouter",
                                            "https://openrouter.ai/api/v1",
                                            "chat_completions",
                                            "openai/gpt-4.1-mini",
                                        ),
                                        (
                                            "Gemini OpenAI",
                                            "https://generativelanguage.googleapis.com/v1beta/openai",
                                            "chat_completions",
                                            "gemini-2.5-flash",
                                        ),
                                        (
                                            "Ollama cục bộ",
                                            "http://localhost:11434/v1",
                                            "chat_completions",
                                            "llama3.2",
                                        ),
                                    ];
                                    let cur_base = self
                                        .ai_draft_settings
                                        .base_url
                                        .trim()
                                        .trim_end_matches('/')
                                        .to_string();
                                    for (label, url, wire, default_model) in presets {
                                        let active = if url.is_empty() {
                                            self.ai_draft_settings.model == default_model
                                                && self.ai_draft_settings.wire_api == wire
                                                && self.ai_draft_settings.web_search
                                        } else {
                                            cur_base.eq_ignore_ascii_case(url)
                                                && self.ai_draft_settings.wire_api == wire
                                        };
                                        let tip = if url.is_empty() {
                                            format!(
                                                "Đặt model {default_model}, wire_api={wire}, bật tìm kiếm web (giữ nguyên Base URL / API Key của bạn)"
                                            )
                                        } else {
                                            format!("{url} ({wire}, model {default_model})")
                                        };
                                        if paint_pill_button(
                                            ui,
                                            label,
                                            active,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .on_hover_text(tip)
                                        .clicked()
                                        {
                                            if !url.is_empty() {
                                                self.ai_draft_settings.base_url = url.to_string();
                                            } else {
                                                self.ai_draft_settings.web_search = true;
                                                if self.ai_draft_settings.base_url.trim().is_empty()
                                                    || self.ai_draft_settings.api_key.trim().is_empty()
                                                {
                                                    self.toast = Some((
                                                        "Đã chọn Hydrogen Medium (gemini-4-hydrogen-medium). Vui lòng nhập Base URL và API Key gateway của bạn.".to_string(),
                                                        false,
                                                        Instant::now(),
                                                    ));
                                                }
                                            }
                                            self.ai_draft_settings.wire_api = wire.to_string();
                                            self.ai_draft_settings.model =
                                                default_model.to_string();
                                        }
                                    }
                                });
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Lưu ý: Các gateway chỉ dành cho coding-CLI (trả về lỗi 403 client_not_allowed) chặn ứng dụng chat desktop theo chính sách máy chủ — LVZ không giả mạo header nhận dạng để vượt qua giới hạn này. Vui lòng chọn endpoint hỗ trợ desktop ở trên.",
                                        )
                                        .size(11.0)
                                        .color(t.text_muted),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("API Key (tự động mã hóa DPAPI theo Windows user):")
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                                ui.horizontal(|ui| {
                                    let key_w = (ui.available_width() - 64.0).max(120.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.ai_draft_settings.api_key)
                                            .password(!self.ai_show_api_key)
                                            .hint_text("sk-...")
                                            .desired_width(key_w),
                                    );
                                    if paint_pill_button(
                                        ui,
                                        if self.ai_show_api_key { "Ẩn" } else { "Hiện" },
                                        false,
                                        CornerRadius::same(8),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        self.ai_show_api_key = !self.ai_show_api_key;
                                    }
                                });
                                ui.add_space(6.0);

                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new("Wire API:").size(11.5).color(t.text_muted));
                                    if ui
                                        .selectable_label(
                                            self.ai_draft_settings.wire_api == "responses",
                                            "Responses (/v1/responses)",
                                        )
                                        .clicked()
                                    {
                                        self.ai_draft_settings.wire_api = "responses".to_string();
                                    }
                                    if ui
                                        .selectable_label(
                                            self.ai_draft_settings.wire_api == "chat_completions",
                                            "Chat Completions",
                                        )
                                        .clicked()
                                    {
                                        self.ai_draft_settings.wire_api = "chat_completions".to_string();
                                    }
                                    if ui
                                        .selectable_label(
                                            self.ai_draft_settings.wire_api == "gemini",
                                            "Google Gemini (v1beta)",
                                        )
                                        .clicked()
                                    {
                                        self.ai_draft_settings.wire_api = "gemini".to_string();
                                    }
                                });
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new(
                                        "Dán cấu hình nhanh (TOML [model_providers.*] hoặc export GOOGLE_GEMINI_BASE_URL=... / export GEMINI_API_KEY=... / export GEMINI_MODEL=...):",
                                    )
                                    .size(11.0)
                                    .color(t.text_muted),
                                );
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.ai_config_paste_draft)
                                        .desired_rows(3)
                                        .desired_width(ui.available_width())
                                        .hint_text(
                                            "[model_providers.custom]\nbase_url = \"https://...\"\n\nhoặc:\nexport GOOGLE_GEMINI_BASE_URL=\"https://...\"\nexport GEMINI_API_KEY=\"...\"\nexport GEMINI_MODEL=\"gemini-4-hydrogen-medium\"",
                                        ),
                                );
                                ui.add_space(3.0);
                                ui.horizontal_wrapped(|ui| {
                                    if paint_pill_button(
                                        ui,
                                        "Áp dụng cấu hình dán",
                                        false,
                                        CornerRadius::same(8),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        match parse_provider_config_paste(
                                            &self.ai_config_paste_draft,
                                            &self.ai_draft_settings,
                                        ) {
                                            Ok(parsed) => {
                                                self.ai_draft_settings = parsed;
                                                self.ai_config_paste_error = None;
                                                self.toast = Some((
                                                    "Đã áp dụng cấu hình AI từ đoạn dán.".to_string(),
                                                    false,
                                                    Instant::now(),
                                                ));
                                            }
                                            Err(err) => {
                                                self.ai_config_paste_error = Some(err);
                                            }
                                        }
                                    }
                                    if !self.ai_config_paste_draft.is_empty()
                                        && paint_pill_button(
                                            ui,
                                            "Xóa ô dán",
                                            false,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                    {
                                        self.ai_config_paste_draft.clear();
                                        self.ai_config_paste_error = None;
                                    }
                                });
                                if let Some(err) = &self.ai_config_paste_error {
                                    ui.label(RichText::new(err).size(11.0).color(t.error_fg));
                                }
                                ui.add_space(6.0);

                                ui.label(RichText::new("Model mặc định:").size(11.5).color(t.text_muted));
                                ui.horizontal(|ui| {
                                    let mw = (ui.available_width() - 140.0).max(120.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.ai_draft_settings.model)
                                            .hint_text(DEFAULT_AI_MODEL)
                                            .desired_width(mw),
                                    );
                                    if paint_pill_button(
                                        ui,
                                        if self.ai_models_loading {
                                            "Đang quét..."
                                        } else {
                                            "Quét /v1/models"
                                        },
                                        false,
                                        CornerRadius::same(8),
                                        &t,
                                    )
                                    .clicked()
                                        && !self.ai_models_loading
                                    {
                                        fetch_models_clicked = true;
                                    }
                                });
                                if let Some(err) = &self.ai_models_error {
                                    ui.label(RichText::new(err).size(11.0).color(t.error_fg));
                                }
                                if !self.ai_models.is_empty() {
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                        for m in &self.ai_models {
                                            if paint_pill_button(
                                                ui,
                                                &m.id,
                                                self.ai_draft_settings.model == m.id,
                                                CornerRadius::same(8),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                self.ai_draft_settings.model = m.id.clone();
                                            }
                                        }
                                    });
                                }

                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.checkbox(
                                        &mut self.ai_draft_settings.web_search,
                                        "Bật Tìm kiếm Web trực tiếp",
                                    );
                                    ui.checkbox(
                                        &mut self.ai_draft_settings.image_generation,
                                        "Bật Tạo hình ảnh AI",
                                    );
                                });

                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("HTTP Headers tùy chỉnh (tùy chọn cho gateway/proxy):")
                                        .size(11.0)
                                        .color(t.text_muted),
                                );
                                let mut remove_idx: Option<usize> = None;
                                for (idx, (hk, hv)) in self.ai_draft_settings.custom_headers.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(format!("{hk}: {hv}")).size(11.0));
                                        if ui.small_button("× Xóa").clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    });
                                }
                                if let Some(idx) = remove_idx {
                                    self.ai_draft_settings.custom_headers.remove(idx);
                                }
                                ui.horizontal(|ui| {
                                    let half = ((ui.available_width() - 68.0) * 0.5).max(70.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.ai_header_key_draft)
                                            .hint_text("Tên header")
                                            .desired_width(half),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.ai_header_val_draft)
                                            .hint_text("Giá trị")
                                            .desired_width(half),
                                    );
                                    if paint_pill_button(ui, "Thêm", false, CornerRadius::same(8), &t)
                                        .clicked()
                                    {
                                        let k = self.ai_header_key_draft.trim().to_string();
                                        let v = self.ai_header_val_draft.trim().to_string();
                                        if !k.is_empty() && !v.is_empty() {
                                            self.ai_draft_settings.custom_headers.push((k, v));
                                            self.ai_header_key_draft.clear();
                                            self.ai_header_val_draft.clear();
                                        }
                                    }
                                });
                            });

                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                            if paint_gradient_cta_button(
                                ui,
                                "Lưu cấu hình AI",
                                Vec2::new(140.0, 32.0),
                                CornerRadius::same(10),
                                &t,
                            )
                            .clicked()
                            {
                                save_settings_clicked = true;
                            }
                            if self.ai_addon_available
                                && paint_pill_button(
                                    ui,
                                    "Mở khung Trợ lý AI",
                                    false,
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                            {
                                self.select_conversation(AI_CONV_ID.to_string());
                                close_clicked = true;
                            }
                            if !self.ai_addon_available
                                && paint_pill_button(
                                    ui,
                                    "Bỏ qua (Dùng Zalo bình thường)",
                                    false,
                                    CornerRadius::same(10),
                                    &t,
                                )
                                .clicked()
                            {
                                dismiss_clicked = true;
                            }
                            if paint_pill_button(ui, "Đóng", false, CornerRadius::same(10), &t)
                                .clicked()
                            {
                                close_clicked = true;
                            }
                        });
                    });
            });

        self.show_ai_modal = open && !close_clicked && !dismiss_clicked;

        if dismiss_clicked {
            self.ai_settings.prompt_dismissed = true;
            self.ai_draft_settings.prompt_dismissed = true;
            let _ = self.worker.tx.send(UiCommand::DismissAiOptionalPrompt);
        }
        if let Some(enabled) = toggle_enabled {
            self.ai_settings.enabled = enabled;
            let _ = self.worker.tx.send(UiCommand::SetAiAddonEnabled { enabled });
        }
        if save_settings_clicked || fetch_models_clicked {
            self.ai_settings = self.ai_draft_settings.clone();
            let _ = self.worker.tx.send(UiCommand::SaveAiSettings {
                settings: Box::new(self.ai_settings.clone()),
            });
            if fetch_models_clicked {
                self.ai_models_loading = true;
                self.ai_models_error = None;
                let _ = self.worker.tx.send(UiCommand::FetchAiModels);
            }
        }
        if check_addon_clicked {
            self.ai_addon_checking = true;
            let _ = self
                .worker
                .tx
                .send(UiCommand::CheckAiAddonRelease { manual: true });
        }
        if download_clicked {
            self.ai_addon_dl_error = None;
            let asset = self.ai_addon_asset.clone().map(Box::new);
            let _ = self
                .worker
                .tx
                .send(UiCommand::InstallAiAddonFromGitHub { asset });
        }
        if cancel_dl_clicked {
            let _ = self.worker.tx.send(UiCommand::CancelAiAddonDownload);
        }
        if use_adjacent_clicked {
            if let Some(adj) = self.ai_adjacent_path.clone() {
                let _ = self
                    .worker
                    .tx
                    .send(UiCommand::UseLocalAiAddonPath { path: adj });
            }
        }
        if browse_exe_clicked {
            self.trigger_ai_addon_exe_picker(ctx);
        }
    }

    fn render_pin_lock_screen(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();
        let cooldown = self.effective_pin_cooldown_secs();
        if cooldown > 0 {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        let mut unlock_pin: Option<String> = None;
        let mut start_qr_recovery = false;
        let mut logout_clicked = false;

        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.chat_bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let screen_r = ui.max_rect();
                if t.has_gradients {
                    paint_linear_gradient(
                        ui.painter(),
                        screen_r,
                        &t.chat_bg_stops(),
                        GradientAxis::Diagonal,
                    );
                }
                if t.has_prism_accents {
                    let top_bar =
                        Rect::from_min_size(screen_r.min, Vec2::new(screen_r.width(), 2.5));
                    paint_prism_hairline(ui.painter(), top_bar);
                }

                ScrollArea::vertical()
                    .id_salt("lvz-pin-lock-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let card_w = (screen_r.width() - 48.0).clamp(240.0, 356.0);
                        ui.add_space(((screen_r.height() - 410.0) * 0.38).max(16.0));
                        ui.vertical_centered(|ui| {
                            let card_cr = CornerRadius::same(18);
                            let card_slot = ui.painter().add(Shape::Noop);
                            let card_resp = Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .corner_radius(card_cr)
                                .inner_margin(Margin::symmetric(24, 22))
                                .show(ui, |ui| {
                                    ui.set_width(card_w);
                                    ui.vertical_centered(|ui| {
                                        self.render_lvz_pixel_logo(ctx, ui, 60.0);
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new("LVZ đang được khóa")
                                                .size(21.0)
                                                .strong()
                                                .color(t.accent),
                                        );
                                        ui.add_space(4.0);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(
                                                    "Nhập mã PIN 5 số để mở khóa và tiếp tục sử dụng",
                                                )
                                                .size(12.0)
                                                .color(t.text_muted),
                                            )
                                            .wrap(),
                                        );
                                        ui.add_space(14.0);

                                        sanitize_5_digit_input(&mut self.pin_unlock_input);
                                        let filled = self.pin_unlock_input.len().min(5);
                                        let mut dots = String::with_capacity(16);
                                        for idx in 0..5 {
                                            if idx > 0 {
                                                dots.push(' ');
                                            }
                                            dots.push(if idx < filled { '●' } else { '○' });
                                        }
                                        Frame::new()
                                            .fill(t.input_bg)
                                            .stroke(Stroke::new(1.0_f32, t.border))
                                            .corner_radius(CornerRadius::same(12))
                                            .inner_margin(Margin::symmetric(18, 8))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(dots)
                                                        .size(20.0)
                                                        .strong()
                                                        .color(if filled > 0 {
                                                            t.accent
                                                        } else {
                                                            t.text_muted
                                                        }),
                                                );
                                            });
                                        ui.add_space(10.0);

                                        let pin_input_id =
                                            ui.make_persistent_id("lvz-pin-unlock-input");
                                        let in_cooldown = cooldown > 0;
                                        let edit_resp = ui.add_enabled(
                                            !in_cooldown,
                                            egui::TextEdit::singleline(&mut self.pin_unlock_input)
                                                .id(pin_input_id)
                                                .password(true)
                                                .hint_text("••••• (5 chữ số)")
                                                .desired_width(196.0)
                                                .horizontal_align(Align::Center),
                                        );
                                        sanitize_5_digit_input(&mut self.pin_unlock_input);
                                        if !in_cooldown
                                            && !self.pin_forgot_confirm
                                            && ctx.memory(|m| m.focused().is_none())
                                        {
                                            edit_resp.request_focus();
                                        }

                                        let enter_pressed = !in_cooldown
                                            && !self.pin_forgot_confirm
                                            && (edit_resp.lost_focus() || edit_resp.has_focus())
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter));

                                        ui.add_space(10.0);
                                        let btn_resp = ui
                                            .add_enabled_ui(!in_cooldown, |ui| {
                                                paint_gradient_cta_button(
                                                    ui,
                                                    "Mở khóa",
                                                    Vec2::new(196.0, 36.0),
                                                    CornerRadius::same(12),
                                                    &t,
                                                )
                                            })
                                            .inner;
                                        if (btn_resp.clicked() || enter_pressed) && !in_cooldown {
                                            match validate_5_digit_pin(&self.pin_unlock_input) {
                                                Ok(()) => {
                                                    unlock_pin =
                                                        Some(self.pin_unlock_input.clone());
                                                }
                                                Err(err) => {
                                                    self.pin_unlock_error = Some(err);
                                                }
                                            }
                                        }

                                        if cooldown > 0 {
                                            ui.add_space(8.0);
                                            Frame::new()
                                                .fill(t.input_bg)
                                                .stroke(Stroke::new(1.0_f32, t.warn_fg))
                                                .corner_radius(CornerRadius::same(10))
                                                .inner_margin(Margin::symmetric(10, 6))
                                                .show(ui, |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "Đã nhập sai quá nhiều lần — thử lại sau {cooldown} giây"
                                                            ))
                                                            .size(11.5)
                                                            .strong()
                                                            .color(t.warn_fg),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                        }

                                        if let Some(err) = &self.pin_unlock_error {
                                            ui.add_space(8.0);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(err)
                                                        .size(11.5)
                                                        .color(t.error_fg),
                                                )
                                                .wrap(),
                                            );
                                        }
                                        if let Some(rec_err) = &self.pin_state.recovery_error {
                                            ui.add_space(8.0);
                                            Frame::new()
                                                .fill(t.input_bg)
                                                .stroke(Stroke::new(1.0_f32, t.error_fg))
                                                .corner_radius(CornerRadius::same(10))
                                                .inner_margin(Margin::symmetric(10, 6))
                                                .show(ui, |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(rec_err)
                                                                .size(11.5)
                                                                .color(t.error_fg),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                        }

                                        ui.add_space(12.0);
                                        if self.pin_forgot_confirm {
                                            Frame::new()
                                                .fill(t.input_bg)
                                                .stroke(Stroke::new(1.0_f32, t.accent))
                                                .corner_radius(CornerRadius::same(12))
                                                .inner_margin(Margin::same(10))
                                                .show(ui, |ui| {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(
                                                                "Xác minh QR bằng đúng tài khoản Zalo đã khóa để gỡ PIN cũ và giữ nguyên 100% tin nhắn cùng dữ liệu cục bộ.",
                                                            )
                                                            .size(11.5)
                                                            .color(t.text_primary),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add_space(8.0);
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(6.0, 6.0);
                                                        if paint_gradient_cta_button(
                                                            ui,
                                                            "Xác nhận mở QR",
                                                            Vec2::new(148.0, 30.0),
                                                            CornerRadius::same(10),
                                                            &t,
                                                        )
                                                        .clicked()
                                                        {
                                                            start_qr_recovery = true;
                                                        }
                                                        if paint_pill_button(
                                                            ui,
                                                            "Hủy",
                                                            false,
                                                            CornerRadius::same(10),
                                                            &t,
                                                        )
                                                        .clicked()
                                                        {
                                                            self.pin_forgot_confirm = false;
                                                        }
                                                    });
                                                });
                                        } else if paint_pill_button(
                                            ui,
                                            "Quên mã PIN? Đăng nhập lại QR (giữ nguyên dữ liệu)",
                                            false,
                                            CornerRadius::same(10),
                                            &t,
                                        )
                                        .clicked()
                                        {
                                            self.pin_forgot_confirm = true;
                                        }

                                        if self.pin_state.recovery_error.is_some() {
                                            ui.add_space(8.0);
                                            if paint_pill_button(
                                                ui,
                                                "Đăng xuất hẳn",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .on_hover_text(
                                                "Xóa phiên và dữ liệu cục bộ để đăng nhập tài khoản Zalo khác",
                                            )
                                            .clicked()
                                            {
                                                logout_clicked = true;
                                            }
                                        }
                                    });
                                });

                            let card_r = card_resp.response.rect;
                            paint_elevated_card_bg(
                                ui.painter(),
                                card_slot,
                                card_r,
                                card_cr,
                                t.card_bg,
                                Stroke::new(1.0_f32, t.border),
                                Some((t.shadow_color, 24, [0, 8])),
                            );
                            if t.has_gradients {
                                let accent_bar = Rect::from_min_size(
                                    card_r.min,
                                    Vec2::new(card_r.width(), 4.0),
                                );
                                paint_rounded_gradient(
                                    ui.painter(),
                                    accent_bar,
                                    CornerRadius {
                                        nw: 18,
                                        ne: 18,
                                        sw: 0,
                                        se: 0,
                                    },
                                    &t.accent_stops(),
                                    GradientAxis::Horizontal,
                                    None,
                                );
                            }
                        });
                        ui.add_space(16.0);
                    });
            });

        if let Some(pin) = unlock_pin {
            self.pin_unlock_error = None;
            let _ = self.worker.tx.send(UiCommand::UnlockWithPin { pin });
        }
        if start_qr_recovery {
            self.pin_forgot_confirm = false;
            self.pin_unlock_error = None;
            self.qr_texture = None;
            let _ = self.worker.tx.send(UiCommand::StartForgotPinQrRecovery);
        }
        if logout_clicked {
            let _ = self.worker.tx.send(UiCommand::Logout);
        }
    }

    fn render_pin_qr_recovery_screen(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();
        let mut refresh_qr_clicked = false;
        let mut cancel_qr_clicked = false;
        let mut logout_clicked = false;

        if matches!(
            self.auth_phase,
            AuthPhase::Initializing
                | AuthPhase::RequestingQr
                | AuthPhase::ScannedWaitingConfirm { .. }
        ) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(t.chat_bg).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let screen_r = ui.max_rect();
                if t.has_gradients {
                    paint_linear_gradient(
                        ui.painter(),
                        screen_r,
                        &t.chat_bg_stops(),
                        GradientAxis::Diagonal,
                    );
                }
                if t.has_prism_accents {
                    let top_bar =
                        Rect::from_min_size(screen_r.min, Vec2::new(screen_r.width(), 2.5));
                    paint_prism_hairline(ui.painter(), top_bar);
                }

                ScrollArea::vertical()
                    .id_salt("lvz-pin-qr-recovery-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let card_w = (screen_r.width() - 48.0).clamp(240.0, 392.0);
                        ui.add_space(14.0);
                        ui.vertical_centered(|ui| {
                            let card_cr = CornerRadius::same(18);
                            let card_slot = ui.painter().add(Shape::Noop);
                            let card_resp = Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .corner_radius(card_cr)
                                .inner_margin(Margin::symmetric(22, 18))
                                .show(ui, |ui| {
                                    ui.set_width(card_w);
                                    ui.vertical_centered(|ui| {
                                        self.render_lvz_pixel_logo(ctx, ui, 52.0);
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new("Khôi phục mã PIN bằng QR")
                                                .size(19.0)
                                                .strong()
                                                .color(t.accent),
                                        );
                                        ui.add_space(6.0);
                                        Frame::new()
                                            .fill(t.input_bg)
                                            .stroke(Stroke::new(1.0_f32, t.accent))
                                            .corner_radius(CornerRadius::same(10))
                                            .inner_margin(Margin::symmetric(12, 8))
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(
                                                            "Quét QR bằng đúng tài khoản Zalo đã khóa để gỡ PIN & khôi phục phiên — 100% tin nhắn và dữ liệu cũ được giữ nguyên",
                                                        )
                                                        .size(11.5)
                                                        .strong()
                                                        .color(t.text_primary),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        ui.add_space(12.0);

                                        match &self.auth_phase {
                                            AuthPhase::Initializing | AuthPhase::RequestingQr => {
                                                ui.add_space(28.0);
                                                ui.spinner();
                                                ui.add_space(10.0);
                                                ui.label(
                                                    RichText::new(
                                                        "Đang lấy mã QR khôi phục từ Zalo...",
                                                    )
                                                    .size(13.0)
                                                    .color(t.text_primary),
                                                );
                                                ui.add_space(28.0);
                                            }
                                            AuthPhase::WaitingScan => {
                                                if let Some(tex) = &self.qr_texture {
                                                    Frame::new()
                                                        .fill(Color32::WHITE)
                                                        .stroke(Stroke::new(1.0_f32, t.border))
                                                        .corner_radius(CornerRadius::same(12))
                                                        .inner_margin(Margin::same(10))
                                                        .show(ui, |ui| {
                                                            ui.image((tex.id(), Vec2::splat(184.0)));
                                                        });
                                                    ui.add_space(8.0);
                                                } else {
                                                    ui.spinner();
                                                    ui.add_space(8.0);
                                                }
                                                ui.label(
                                                    RichText::new(
                                                        "Mở Zalo trên điện thoại và quét mã",
                                                    )
                                                    .size(13.0)
                                                    .strong()
                                                    .color(t.text_primary),
                                                );
                                            }
                                            AuthPhase::ScannedWaitingConfirm { user_name } => {
                                                ui.add_space(24.0);
                                                ui.spinner();
                                                ui.add_space(10.0);
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Đã quét bởi: {user_name}"
                                                    ))
                                                    .size(14.5)
                                                    .strong()
                                                    .color(t.accent),
                                                );
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new(
                                                        "Hãy bấm Xác nhận đăng nhập trên điện thoại",
                                                    )
                                                    .size(12.0)
                                                    .color(t.text_primary),
                                                );
                                                ui.add_space(24.0);
                                            }
                                            AuthPhase::OfflineRetry(reason) => {
                                                ui.label(
                                                    RichText::new(reason)
                                                        .size(12.0)
                                                        .color(t.warn_fg),
                                                );
                                            }
                                            AuthPhase::Expired(reason)
                                            | AuthPhase::Error(reason) => {
                                                ui.label(
                                                    RichText::new(reason)
                                                        .size(12.0)
                                                        .color(t.error_fg),
                                                );
                                            }
                                            AuthPhase::Authenticated => {
                                                ui.spinner();
                                                ui.label(
                                                    RichText::new("Đang xác minh tài khoản...")
                                                        .size(12.5)
                                                        .color(t.text_primary),
                                                );
                                            }
                                        }

                                        if let Some(err) = &self.pin_state.recovery_error {
                                            ui.add_space(8.0);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(err)
                                                        .size(11.5)
                                                        .color(t.error_fg),
                                                )
                                                .wrap(),
                                            );
                                        }

                                        ui.add_space(14.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                            if paint_pill_button(
                                                ui,
                                                "Làm mới QR",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                refresh_qr_clicked = true;
                                            }
                                            if paint_pill_button(
                                                ui,
                                                "Quay lại nhập PIN",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                cancel_qr_clicked = true;
                                            }
                                            if paint_pill_button(
                                                ui,
                                                "Đăng xuất hẳn",
                                                false,
                                                CornerRadius::same(10),
                                                &t,
                                            )
                                            .on_hover_text(
                                                "Xóa phiên và toàn bộ dữ liệu cũ để đăng nhập tài khoản khác",
                                            )
                                            .clicked()
                                            {
                                                logout_clicked = true;
                                            }
                                        });
                                    });
                                });

                            let card_r = card_resp.response.rect;
                            paint_elevated_card_bg(
                                ui.painter(),
                                card_slot,
                                card_r,
                                card_cr,
                                t.card_bg,
                                Stroke::new(1.0_f32, t.border),
                                Some((t.shadow_color, 24, [0, 8])),
                            );
                        });
                        ui.add_space(16.0);
                    });
            });

        if refresh_qr_clicked {
            self.qr_texture = None;
            let _ = self.worker.tx.send(UiCommand::StartForgotPinQrRecovery);
        }
        if cancel_qr_clicked {
            let _ = self.worker.tx.send(UiCommand::CancelForgotPinQrRecovery);
        }
        if logout_clicked {
            let _ = self.worker.tx.send(UiCommand::Logout);
        }
    }

    fn render_notification_settings_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_notification_modal;
        let t = self.theme.spec();
        let max_sz = modal_inner_max_size(ctx, Vec2::new(280.0, 220.0));
        let modal_w = 500.0_f32.min((max_sz.x - 12.0).max(260.0));
        let modal_h = 520.0_f32.min((max_sz.y - 24.0).max(200.0));

        let mut close_clicked = false;
        let mut send_test_notify = false;
        let mut changed = false;

        egui::Window::new("Cài đặt thông báo")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(Vec2::new(modal_w, modal_h))
            .max_size(max_sz)
            .constrain_to(ctx.screen_rect())
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_min_width((modal_w - 20.0).max(220.0));
                ScrollArea::vertical()
                    .id_salt("lvz-notify-settings-scroll")
                    .max_height((modal_h - 46.0).max(150.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        // Section 1: Per-type notification toggles
                        Frame::new()
                            .fill(t.input_bg)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if self.notification_settings.enabled {
                                    t.online_dot
                                } else {
                                    t.border
                                },
                            ))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("Bật/tắt từng loại thông báo")
                                        .size(13.0)
                                        .strong()
                                        .color(t.text_primary),
                                );
                                ui.add_space(6.0);
                                if ui
                                    .checkbox(
                                        &mut self.notification_settings.enabled,
                                        "Bật thông báo Windows",
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                                ui.add_space(4.0);
                                ui.add_enabled_ui(self.notification_settings.enabled, |ui| {
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.direct_messages,
                                            "Tin nhắn 1-1",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.group_messages,
                                            "Tin nhắn nhóm",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.incoming_calls,
                                            "Cuộc gọi đến",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.play_sound,
                                            "Âm thanh thông báo",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.flash_taskbar,
                                            "Nhấp nháy biểu tượng Taskbar",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.notification_settings.show_preview,
                                            "Hiển thị nội dung xem trước tin nhắn",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self
                                                .notification_settings
                                                .mute_active_focused_conv,
                                            "Không báo khi đang mở & xem đúng hội thoại",
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                });
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    if paint_pill_button(
                                        ui,
                                        "Gửi thông báo thử",
                                        false,
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        send_test_notify = true;
                                    }
                                    ui.label(
                                        RichText::new("Mẹo: Chuột phải biểu tượng LVZ ở Taskbar/khay hệ thống để Mở / Tắt nhanh / Thoát.")
                                            .size(11.0)
                                            .color(t.text_muted),
                                    );
                                });
                            });

                        ui.add_space(10.0);

                        // Section 2: Per-conversation notification toggles
                        Frame::new()
                            .fill(t.input_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Thông báo theo từng hội thoại")
                                            .size(13.0)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    let muted_cnt =
                                        self.notification_settings.muted_conv_ids.len();
                                    ui.label(
                                        RichText::new(format!("({muted_cnt} đang tắt)"))
                                            .size(11.5)
                                            .color(if muted_cnt > 0 {
                                                t.accent
                                            } else {
                                                t.text_muted
                                            }),
                                    );
                                    if muted_cnt > 0
                                        && paint_pill_button(
                                            ui,
                                            "Bật lại tất cả",
                                            false,
                                            CornerRadius::same(9),
                                            &t,
                                        )
                                        .clicked()
                                    {
                                        self.notification_settings.muted_conv_ids.clear();
                                        changed = true;
                                    }
                                });
                                ui.add_space(6.0);
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.notify_conv_filter)
                                        .id(egui::Id::new("lvz_notify_conv_filter_input"))
                                        .hint_text("Tìm nhanh hội thoại để bật/tắt thông báo...")
                                        .desired_width(ui.available_width()),
                                );
                                ui.add_space(6.0);

                                let q = self.notify_conv_filter.trim().to_lowercase();
                                let mut row_convs: Vec<(String, String, bool)> = self
                                    .conversations
                                    .iter()
                                    .filter(|c| c.id != AI_CONV_ID)
                                    .filter(|c| {
                                        q.is_empty() || c.name.to_lowercase().contains(&q)
                                    })
                                    .map(|c| (c.id.clone(), c.name.clone(), c.is_group))
                                    .collect();
                                row_convs.sort_by(|a, b| {
                                    let ma = self.notification_settings.is_conv_muted(&a.0);
                                    let mb = self.notification_settings.is_conv_muted(&b.0);
                                    mb.cmp(&ma).then_with(|| a.1.cmp(&b.1))
                                });

                                if row_convs.is_empty() {
                                    ui.label(
                                        RichText::new("Chưa có hội thoại nào khớp.")
                                            .size(11.5)
                                            .color(t.text_muted),
                                    );
                                } else {
                                    ScrollArea::vertical()
                                        .id_salt("lvz-notify-conv-list")
                                        .max_height(180.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            for (cid, name, is_group) in row_convs {
                                                let is_muted = self
                                                    .notification_settings
                                                    .is_conv_muted(&cid);
                                                let tag = if is_group { "[Nhóm]" } else { "[1-1]" };
                                                ui.horizontal(|ui| {
                                                    ui.with_layout(
                                                        Layout::right_to_left(Align::Center),
                                                        |ui| {
                                                            if paint_pill_button(
                                                                ui,
                                                                if is_muted {
                                                                    "Đang tắt"
                                                                } else {
                                                                    "Đang bật"
                                                                },
                                                                !is_muted,
                                                                CornerRadius::same(9),
                                                                &t,
                                                            )
                                                            .clicked()
                                                            {
                                                                self.notification_settings
                                                                    .toggle_conv_muted(&cid);
                                                                changed = true;
                                                            }
                                                            ui.with_layout(
                                                                Layout::left_to_right(Align::Center),
                                                                |ui| {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            RichText::new(format!(
                                                                                "{tag} {name}"
                                                                            ))
                                                                            .size(12.0)
                                                                            .color(if is_muted {
                                                                                t.text_muted
                                                                            } else {
                                                                                t.text_primary
                                                                            }),
                                                                        )
                                                                        .truncate(),
                                                                    );
                                                                },
                                                            );
                                                        },
                                                    );
                                                });
                                                ui.add_space(3.0);
                                            }
                                        });
                                }
                            });
                    });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if paint_pill_button(ui, "Đóng", false, CornerRadius::same(10), &t).clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.show_notification_modal = open && !close_clicked;
        if changed {
            self.save_notification_settings();
        }
        if send_test_notify {
            if let Some(notifier) = &mut self.notifier {
                notifier.notify_with_options(
                    "LVZ — Thông báo thử",
                    "Cài đặt thông báo Windows đang hoạt động bình thường!",
                    self.notification_settings.play_sound,
                    self.notification_settings.flash_taskbar,
                );
            } else {
                self.toast = Some((
                    "Thông báo thử chỉ chạy trên bản Windows GUI.".to_string(),
                    false,
                    Instant::now(),
                ));
            }
        }
    }

    fn render_pin_settings_modal(&mut self, ctx: &egui::Context) {
        let mut open = self.show_pin_modal;
        let t = self.theme.spec();
        let max_sz = modal_inner_max_size(ctx, Vec2::new(280.0, 220.0));
        let modal_w = 460.0_f32.min((max_sz.x - 12.0).max(260.0));
        let modal_h = 410.0_f32.min((max_sz.y - 24.0).max(190.0));

        let max_idx = AUTO_LOCK_PRESET_SECS.len().saturating_sub(1);
        self.pin_slider_idx = self.pin_slider_idx.min(max_idx);

        let mut close_clicked = false;
        let mut save_timeout_secs: Option<u32> = None;
        let mut lock_now_clicked = false;
        let mut submit_setup: Option<(Option<String>, String, u32)> = None;
        let mut submit_disable: Option<String> = None;

        egui::Window::new("Khóa mã PIN 5 số & Tự động khóa")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(Vec2::new(modal_w, modal_h))
            .max_size(max_sz)
            .constrain_to(ctx.screen_rect())
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_min_width((modal_w - 20.0).max(220.0));
                ScrollArea::vertical()
                    .id_salt("lvz-pin-settings-scroll")
                    .max_height((modal_h - 8.0).max(160.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        // Status card
                        Frame::new()
                            .fill(t.input_bg)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if self.pin_state.enabled {
                                    t.online_dot
                                } else {
                                    t.border
                                },
                            ))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Trạng thái bảo mật:")
                                            .size(12.5)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    if self.pin_state.enabled {
                                        ui.label(
                                            RichText::new(format!(
                                                "• Đang BẬT (Tự khóa: {})",
                                                format_timeout_label(self.pin_state.auto_lock_secs)
                                            ))
                                            .size(12.0)
                                            .strong()
                                            .color(t.online_dot),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new("• Đang TẮT")
                                                .size(12.0)
                                                .strong()
                                                .color(t.warn_fg),
                                        );
                                    }
                                });
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "PBKDF2-HMAC-SHA256 + Windows DPAPI. Khi bật, LVZ tự động khóa ngay khi khởi động (locked-on-startup) và sau thời gian không thao tác.",
                                        )
                                        .size(11.5)
                                        .color(t.text_muted),
                                    )
                                    .wrap(),
                                );
                                if self.pin_state.enabled {
                                    ui.add_space(8.0);
                                    if paint_pill_button(
                                        ui,
                                        "🔒 Khóa ngay (Ctrl+L)",
                                        true,
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        lock_now_clicked = true;
                                    }
                                }
                            });

                        ui.add_space(10.0);

                        // Auto-lock timeout slider
                        Frame::new()
                            .fill(t.card_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("1. Thời gian tự động khóa khi không thao tác:")
                                        .size(12.5)
                                        .strong()
                                        .color(t.text_primary),
                                );
                                ui.add_space(6.0);
                                let selected_secs = AUTO_LOCK_PRESET_SECS[self.pin_slider_idx];
                                let slider = egui::Slider::new(&mut self.pin_slider_idx, 0..=max_idx)
                                    .custom_formatter(|v, _| {
                                        let idx = (v.round() as usize)
                                            .min(AUTO_LOCK_PRESET_SECS.len() - 1);
                                        format_timeout_label(AUTO_LOCK_PRESET_SECS[idx]).to_string()
                                    })
                                    .show_value(true);
                                ui.add(slider);
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "Mức đang chọn: {}",
                                            format_timeout_label(selected_secs)
                                        ))
                                        .size(11.5)
                                        .color(t.text_muted),
                                    );
                                    if self.pin_state.enabled
                                        && paint_pill_button(
                                            ui,
                                            "Lưu thời gian tự khóa",
                                            false,
                                            CornerRadius::same(8),
                                            &t,
                                        )
                                        .clicked()
                                    {
                                        save_timeout_secs = Some(selected_secs);
                                    }
                                });
                            });

                        ui.add_space(10.0);

                        // Setup / Change / Disable PIN
                        let selected_secs = AUTO_LOCK_PRESET_SECS[self.pin_slider_idx];
                        Frame::new()
                            .fill(t.card_bg)
                            .stroke(Stroke::new(1.0_f32, t.border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                let title = if self.pin_state.enabled {
                                    "2. Đổi mã PIN hoặc Tắt khóa PIN:"
                                } else {
                                    "2. Thiết lập mã PIN 5 số mới:"
                                };
                                ui.label(
                                    RichText::new(title)
                                        .size(12.5)
                                        .strong()
                                        .color(t.text_primary),
                                );
                                ui.add_space(4.0);
                                ui.checkbox(
                                    &mut self.pin_setup_show_digits,
                                    "Hiện chữ số PIN khi nhập",
                                );
                                ui.add_space(6.0);

                                let mask = !self.pin_setup_show_digits;
                                let input_w = (ui.available_width() - 8.0).clamp(160.0, 260.0);

                                if self.pin_state.enabled {
                                    ui.label(
                                        RichText::new("Mã PIN hiện tại (5 chữ số):")
                                            .size(11.5)
                                            .color(t.text_muted),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.pin_setup_current)
                                            .password(mask)
                                            .hint_text("•••••")
                                            .desired_width(input_w),
                                    );
                                    sanitize_5_digit_input(&mut self.pin_setup_current);
                                    ui.add_space(6.0);
                                }

                                ui.label(
                                    RichText::new("Mã PIN mới (5 chữ số):")
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.pin_setup_new)
                                        .password(mask)
                                        .hint_text("•••••")
                                        .desired_width(input_w),
                                );
                                sanitize_5_digit_input(&mut self.pin_setup_new);
                                ui.add_space(6.0);

                                ui.label(
                                    RichText::new("Xác nhận mã PIN mới:")
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.pin_setup_confirm)
                                        .password(mask)
                                        .hint_text("•••••")
                                        .desired_width(input_w),
                                );
                                sanitize_5_digit_input(&mut self.pin_setup_confirm);

                                if let Some(err) = &self.pin_setup_error {
                                    ui.add_space(6.0);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(err).size(11.5).color(t.error_fg),
                                        )
                                        .wrap(),
                                    );
                                }

                                ui.add_space(10.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                                    let cta_label = if self.pin_state.enabled {
                                        "Đổi mã PIN"
                                    } else {
                                        "Bật khóa PIN 5 số"
                                    };
                                    if paint_gradient_cta_button(
                                        ui,
                                        cta_label,
                                        Vec2::new(150.0, 32.0),
                                        CornerRadius::same(10),
                                        &t,
                                    )
                                    .clicked()
                                    {
                                        if self.pin_state.enabled {
                                            if let Err(e) =
                                                validate_5_digit_pin(&self.pin_setup_current)
                                            {
                                                self.pin_setup_error = Some(format!(
                                                    "PIN hiện tại: {e}"
                                                ));
                                            } else if let Err(e) =
                                                validate_5_digit_pin(&self.pin_setup_new)
                                            {
                                                self.pin_setup_error =
                                                    Some(format!("PIN mới: {e}"));
                                            } else if self.pin_setup_new != self.pin_setup_confirm {
                                                self.pin_setup_error = Some(
                                                    "Mã PIN mới và xác nhận không khớp."
                                                        .to_string(),
                                                );
                                            } else {
                                                submit_setup = Some((
                                                    Some(self.pin_setup_current.clone()),
                                                    self.pin_setup_new.clone(),
                                                    selected_secs,
                                                ));
                                            }
                                        } else if let Err(e) =
                                            validate_5_digit_pin(&self.pin_setup_new)
                                        {
                                            self.pin_setup_error = Some(e);
                                        } else if self.pin_setup_new != self.pin_setup_confirm {
                                            self.pin_setup_error = Some(
                                                "Mã PIN và xác nhận không khớp.".to_string(),
                                            );
                                        } else {
                                            submit_setup = Some((
                                                None,
                                                self.pin_setup_new.clone(),
                                                selected_secs,
                                            ));
                                        }
                                    }

                                    if self.pin_state.enabled
                                        && paint_pill_button(
                                            ui,
                                            "Tắt khóa PIN",
                                            false,
                                            CornerRadius::same(10),
                                            &t,
                                        )
                                        .clicked()
                                    {
                                        match validate_5_digit_pin(&self.pin_setup_current) {
                                            Ok(()) => {
                                                submit_disable =
                                                    Some(self.pin_setup_current.clone());
                                            }
                                            Err(_) => {
                                                self.pin_setup_error = Some(
                                                    "Nhập mã PIN hiện tại (5 chữ số) để xác minh trước khi tắt khóa PIN."
                                                        .to_string(),
                                                );
                                            }
                                        }
                                    }
                                });
                            });

                        ui.add_space(10.0);
                        if paint_pill_button(ui, "Đóng", false, CornerRadius::same(10), &t).clicked()
                        {
                            close_clicked = true;
                        }
                    });
            });

        self.show_pin_modal = open && !close_clicked;
        if !self.show_pin_modal {
            self.clear_pin_setup_inputs();
        }

        if let Some(secs) = save_timeout_secs {
            let _ = self
                .worker
                .tx
                .send(UiCommand::UpdatePinAutoLock { auto_lock_secs: secs });
        }
        if let Some((current_pin, new_pin, auto_lock_secs)) = submit_setup {
            self.clear_pin_setup_inputs();
            let _ = self.worker.tx.send(UiCommand::SetupPin {
                current_pin,
                new_pin,
                auto_lock_secs,
            });
        }
        if let Some(current_pin) = submit_disable {
            self.clear_pin_setup_inputs();
            let _ = self.worker.tx.send(UiCommand::SetPinEnabled {
                current_pin,
                enabled: false,
            });
        }
        if lock_now_clicked && self.pin_state.enabled {
            self.clear_transient_state_for_lock(ctx);
            self.pin_auto_lock_sent = true;
            let _ = self.worker.tx.send(UiCommand::LockNow);
        }
    }

    fn render_app_frame(&mut self, ctx: &egui::Context) {
        self.drain_picker_results();
        self.drain_events(ctx);
        let tray_actions = self
            .notifier
            .as_ref()
            .map(WinNotifier::drain_actions)
            .unwrap_or_default();
        if !tray_actions.is_empty() {
            self.apply_tray_actions(ctx, &tray_actions);
        }

        // Track active IME composition state (e.g. Vietnamese Telex/VNI) and real user activity for idle auto-lock.
        let mut had_user_activity = false;
        ctx.input(|i| {
            for ev in &i.events {
                match ev {
                    egui::Event::Ime(ime) => {
                        had_user_activity = true;
                        match ime {
                            egui::ImeEvent::Preedit(s) => {
                                self.ime_composing = !s.is_empty();
                            }
                            egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => {
                                self.ime_composing = false;
                            }
                            egui::ImeEvent::Enabled => {}
                        }
                    }
                    egui::Event::PointerMoved(_)
                    | egui::Event::PointerButton { pressed: true, .. }
                    | egui::Event::MouseWheel { .. }
                    | egui::Event::Key { pressed: true, .. }
                    | egui::Event::Text(_) => {
                        had_user_activity = true;
                    }
                    _ => {}
                }
            }
        });
        if had_user_activity {
            self.last_user_activity = Instant::now();
        }

        if let Some((_, _, started)) = &self.toast {
            if started.elapsed().as_secs_f32() >= 4.0 {
                self.toast = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }
        if let Some((_, started)) = &self.highlighted_msg {
            if started.elapsed().as_secs_f32() >= 6.0 {
                self.highlighted_msg = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(250));
            }
        }

        if self.last_ram_sample.elapsed().as_secs_f32() >= 2.0 {
            self.ram = sample_current_process_ram();
            self.last_ram_sample = Instant::now();
        }

        if !self.is_pin_locked() && self.pin_state.enabled && self.pin_state.auto_lock_secs > 0 {
            let timeout = Duration::from_secs(u64::from(self.pin_state.auto_lock_secs));
            if !self.pin_auto_lock_sent && self.last_user_activity.elapsed() >= timeout {
                self.clear_transient_state_for_lock(ctx);
                self.pin_auto_lock_sent = true;
                let _ = self.worker.tx.send(UiCommand::LockNow);
            } else {
                ctx.request_repaint_after(Duration::from_secs(2));
            }
        }

        // CRITICAL SECURITY GATE: fail-closed lock screen BEFORE any main chat, shortcuts, or modals.
        if self.is_pin_locked() {
            if self.pin_state.recovery_qr_active {
                self.render_pin_qr_recovery_screen(ctx);
            } else {
                self.render_pin_lock_screen(ctx);
            }
            self.render_toast_overlay(ctx);
            return;
        }

        if self.pin_state.enabled
            && !self.any_modal_open()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::L))
        {
            self.clear_transient_state_for_lock(ctx);
            self.pin_auto_lock_sent = true;
            let _ = self.worker.tx.send(UiCommand::LockNow);
        }

        let blocking_modal = self.lightbox.is_some()
            || self.map_modal.is_some()
            || self.forward_modal.is_some()
            || self.group_call_modal.is_some()
            || self.ai_send_modal.is_some()
            || self.show_accounts_modal
            || self.show_theme_modal
            || self.show_notification_modal
            || self.show_update_modal
            || self.show_ai_modal
            || self.show_pin_modal;

        if (!self.any_modal_open() || self.show_theme_modal)
            && ctx.input_mut(|i| {
                i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::T)
            })
        {
            let next = self.theme.next();
            self.set_theme(ctx, next);
        }

        if let Some(lb) = &mut self.lightbox {
            if !lb.took_focus {
                if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(focused_id));
                }
                lb.took_focus = true;
            }
        }

        if self.auth_phase == AuthPhase::Authenticated {
            if !blocking_modal
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K))
            {
                if self.show_global_search {
                    self.close_global_search();
                } else {
                    self.open_global_search();
                }
            }
            if !self.any_modal_open()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
            {
                if self.show_chat_search {
                    self.close_chat_search();
                } else {
                    self.open_chat_search();
                }
            }
            if !self.any_modal_open()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::I))
            {
                self.show_info_panel = !self.show_info_panel;
                if self.show_info_panel {
                    if let Some(conv) = self
                        .selected_conv_id
                        .as_ref()
                        .and_then(|id| self.conversations.iter().find(|c| &c.id == id))
                        .cloned()
                    {
                        self.load_active_info_tab(&conv, false);
                    }
                }
            }
        }

        let any_esc_target = self.show_update_modal
            || self.show_ai_modal
            || self.show_pin_modal
            || self.show_theme_modal
            || self.show_notification_modal
            || self.show_accounts_modal
            || self.ai_send_modal.is_some()
            || self.map_modal.is_some()
            || self.forward_modal.is_some()
            || self.group_call_modal.is_some()
            || self.show_global_search
            || (self.auth_phase == AuthPhase::Authenticated && self.show_chat_search);
        if self.lightbox.is_none()
            && any_esc_target
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            if self.show_ai_modal {
                self.show_ai_modal = false;
            } else if self.show_pin_modal {
                self.show_pin_modal = false;
                self.clear_pin_setup_inputs();
            } else if self.ai_send_modal.is_some() {
                self.ai_send_modal = None;
            } else if self.show_update_modal {
                self.show_update_modal = false;
            } else if self.show_theme_modal {
                self.show_theme_modal = false;
            } else if self.show_notification_modal {
                self.show_notification_modal = false;
            } else if self.show_accounts_modal {
                self.show_accounts_modal = false;
            } else if self.map_modal.is_some() {
                self.map_modal = None;
                self.map_search_req_id = self.map_search_req_id.wrapping_add(1);
            } else if self.forward_modal.is_some() {
                self.forward_modal = None;
            } else if self.group_call_modal.is_some() {
                self.group_call_modal = None;
            } else if self.show_global_search {
                self.close_global_search();
            } else {
                self.close_chat_search();
            }
        }

        if let Some(lb) = &mut self.lightbox {
            if !lb.took_focus {
                if let Some(focused_id) = ctx.memory(|m| m.focused()) {
                    ctx.memory_mut(|m| m.surrender_focus(focused_id));
                }
                lb.took_focus = true;
            }
        }

        if self.auth_phase == AuthPhase::Authenticated {
            self.render_main_chat(ctx);
        } else {
            self.render_login_screen(ctx);
        }

        if self.show_global_search {
            self.render_global_search_modal(ctx);
        }
        if self.map_modal.is_some() {
            self.render_map_modal(ctx);
        }
        if self.forward_modal.is_some() {
            self.render_forward_modal(ctx);
        }
        if self.group_call_modal.is_some() {
            self.render_group_call_modal(ctx);
        }
        if self.lightbox.is_some() {
            self.render_image_lightbox(ctx);
        }
        if self.show_accounts_modal {
            self.render_accounts_modal(ctx);
        }
        if self.show_theme_modal {
            self.render_theme_modal(ctx);
        }
        if self.show_notification_modal {
            self.render_notification_settings_modal(ctx);
        }
        if self.show_update_modal {
            self.render_update_modal(ctx);
        }
        if self.ai_send_modal.is_some() {
            self.render_ai_send_modal(ctx);
        }
        if self.show_ai_modal {
            self.render_ai_setup_modal(ctx);
        }
        if self.show_pin_modal {
            self.render_pin_settings_modal(ctx);
        }
        self.render_toast_overlay(ctx);
        self.render_file_download_overlay(ctx);
    }
}

impl eframe::App for ZaloNativeApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.render_app_frame(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.worker.shutdown_and_wait();
    }
}

fn modal_inner_max_size(ctx: &egui::Context, min_sz: Vec2) -> Vec2 {
    (ctx.screen_rect().size() - Vec2::new(36.0, 64.0)).max(min_sz)
}

fn advance_search_debounce(
    ctx: &egui::Context,
    debounce_at: &mut Option<Instant>,
    trigger_now: bool,
    schedule_debounce: bool,
) -> bool {
    if trigger_now {
        *debounce_at = None;
        return true;
    }
    let now = Instant::now();
    if schedule_debounce {
        let wait = Duration::from_millis(SEARCH_DEBOUNCE_MS);
        *debounce_at = Some(now + wait);
        ctx.request_repaint_after(wait + Duration::from_millis(20));
        return false;
    }
    if let Some(due) = *debounce_at {
        if now >= due {
            *debounce_at = None;
            return true;
        }
        ctx.request_repaint_after(due.saturating_duration_since(now) + Duration::from_millis(16));
    }
    false
}

fn default_pin_status_snapshot() -> PinStatusSnapshot {
    PinStatusSnapshot {
        has_pin: false,
        enabled: false,
        locked: false,
        auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
        failed_attempts: 0,
        cooldown_remaining_secs: 0,
        recovery_qr_active: false,
        locked_uid: String::new(),
        recovery_error: None,
    }
}

fn sanitize_5_digit_input(s: &mut String) {
    s.retain(|c| c.is_ascii_digit());
    s.truncate(5);
}

fn build_theme_visuals(t: ThemeSpec) -> egui::Visuals {
    let mut visuals = if t.is_dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = t.chat_bg;
    visuals.window_fill = t.card_bg;
    visuals.extreme_bg_color = t.input_bg;
    visuals.faint_bg_color = t.card_bg;
    visuals.override_text_color = Some(t.text_primary);
    visuals.selection.bg_fill = t.sidebar_item_selected;
    visuals.selection.stroke = Stroke::new(1.0_f32, t.accent);
    visuals.window_stroke = Stroke::new(1.0_f32, t.border);
    visuals.window_corner_radius = CornerRadius::same(t.window_radius);
    visuals.menu_corner_radius = CornerRadius::same(t.card_radius);
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: t.shadow_color,
    };
    visuals.window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: t.shadow_color,
    };
    let wr = CornerRadius::same(t.widget_radius);
    visuals.widgets.noninteractive.corner_radius = wr;
    visuals.widgets.noninteractive.bg_fill = t.card_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, t.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.inactive.corner_radius = wr;
    visuals.widgets.inactive.bg_fill = t.card_bg;
    visuals.widgets.inactive.weak_bg_fill = t.card_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, t.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.hovered.corner_radius = wr;
    visuals.widgets.hovered.bg_fill = t.sidebar_item_hover;
    visuals.widgets.hovered.weak_bg_fill = t.sidebar_item_hover;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, t.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.active.corner_radius = wr;
    visuals.widgets.active.bg_fill = t.sidebar_item_selected;
    visuals.widgets.active.weak_bg_fill = t.sidebar_item_selected;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, t.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.open.corner_radius = wr;
    visuals.widgets.open.bg_fill = t.header_bg;
    visuals.widgets.open.weak_bg_fill = t.header_bg;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, t.border);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals
}

fn paint_gradient_cta_button(
    ui: &mut egui::Ui,
    label: &str,
    min_size: Vec2,
    radius: CornerRadius,
    t: &ThemeSpec,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(13.0),
        t.accent_fg,
    );
    let size = Vec2::new(
        (galley.size().x + 24.0).max(min_size.x),
        (galley.size().y + 12.0).max(min_size.y),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if t.has_gradients {
        paint_soft_shadow(ui.painter(), rect, radius, t.shadow_color, 10, [0, 2]);
        let border = if resp.hovered() {
            Some(Stroke::new(1.25_f32, t.accent_fg))
        } else {
            None
        };
        paint_rounded_gradient(
            ui.painter(),
            rect,
            radius,
            &t.accent_stops(),
            GradientAxis::Horizontal,
            border,
        );
    } else {
        ui.painter().rect(
            rect,
            radius,
            t.accent,
            if resp.hovered() {
                Stroke::new(1.25_f32, t.accent_fg)
            } else {
                Stroke::NONE
            },
            StrokeKind::Inside,
        );
    }
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            radius,
            Color32::from_rgba_unmultiplied(255, 255, 255, 22),
        );
    }
    ui.painter().galley(
        rect.center() - galley.size() * 0.5,
        galley,
        t.accent_fg,
    );
    resp
}

fn paint_pill_button(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    radius: CornerRadius,
    t: &ThemeSpec,
) -> egui::Response {
    let fg = if active { t.accent } else { t.text_primary };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.0), fg);
    let size = Vec2::new(
        (galley.size().x + 18.0).max(32.0),
        (galley.size().y + 10.0).max(25.0),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let fill = if active {
        t.sidebar_item_selected
    } else if hovered {
        t.sidebar_item_hover
    } else {
        t.card_bg
    };
    let border_col = if active || hovered { t.accent } else { t.border };
    ui.painter().rect(
        rect,
        radius,
        fill,
        Stroke::new(1.0_f32, border_col),
        StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, fg);
    resp
}

fn render_active_call_banner(
    ui: &mut egui::Ui,
    call_label: &str,
    t: &ThemeSpec,
) -> (bool, Rect, Rect) {
    let mut end_call_clicked = false;
    let mut left_rect = Rect::NOTHING;
    let mut right_rect = Rect::NOTHING;
    let call_stroke = Stroke::new(
        1.2_f32,
        Color32::from_rgba_unmultiplied(t.online_dot.r(), t.online_dot.g(), t.online_dot.b(), 150),
    );
    Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin::symmetric(16, 4))
        .show(ui, |ui| {
            let cr = CornerRadius::same(12);
            let slot = ui.painter().add(Shape::Noop);
            let br = Frame::new()
                .fill(Color32::TRANSPARENT)
                .corner_radius(cr)
                .inner_margin(Margin::symmetric(14, 7))
                .show(ui, |ui| {
                    let (lr, rr) = render_right_action_row(
                        ui,
                        28.0,
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Kết thúc")
                                            .size(11.5)
                                            .strong()
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgb(190, 24, 54))
                                    .corner_radius(CornerRadius::same(9)),
                                )
                                .clicked()
                            {
                                end_call_clicked = true;
                            }
                        },
                        |ui| {
                            ui.spinner();
                            ui.add(
                                egui::Label::new(
                                    RichText::new(call_label)
                                        .size(12.0)
                                        .strong()
                                        .color(t.text_primary),
                                )
                                .truncate(),
                            )
                            .on_hover_text(call_label);
                        },
                    );
                    left_rect = lr;
                    right_rect = rr;
                });
            paint_elevated_card_bg(
                ui.painter(),
                slot,
                br.response.rect,
                cr,
                t.card_bg,
                call_stroke,
                Some((t.shadow_color, 10, [0, 2])),
            );
        });
    (end_call_clicked, left_rect, right_rect)
}

fn render_mobile_sync_banner(
    ui: &mut egui::Ui,
    active: bool,
    banner_text: &str,
    t: &ThemeSpec,
) -> (bool, bool, Rect, Rect) {
    let mut cancel_mobile = false;
    let mut dismiss_banner = false;
    let mut left_rect = Rect::NOTHING;
    let mut right_rect = Rect::NOTHING;
    let banner_kind = classify_mobile_sync_banner(active, banner_text);
    let banner_base = match banner_kind {
        MobileSyncBannerKind::Active => t.accent,
        MobileSyncBannerKind::Success => t.online_dot,
        MobileSyncBannerKind::Warning => t.warn_fg,
        MobileSyncBannerKind::Error => t.error_fg,
    };
    let banner_stroke = Stroke::new(
        1.2_f32,
        Color32::from_rgba_unmultiplied(
            banner_base.r(),
            banner_base.g(),
            banner_base.b(),
            135,
        ),
    );
    Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin::symmetric(16, 6))
        .show(ui, |ui| {
            let cr = CornerRadius::same(12);
            let slot = ui.painter().add(Shape::Noop);
            let br = Frame::new()
                .fill(Color32::TRANSPARENT)
                .corner_radius(cr)
                .inner_margin(Margin::symmetric(14, 7))
                .show(ui, |ui| {
                    let (lr, rr) = render_right_action_row(
                        ui,
                        28.0,
                        |ui| {
                            if active {
                                if paint_pill_button(ui, "Hủy", false, CornerRadius::same(9), t)
                                    .clicked()
                                {
                                    cancel_mobile = true;
                                }
                            } else if paint_pill_button(
                                ui,
                                "Đóng",
                                false,
                                CornerRadius::same(9),
                                t,
                            )
                            .clicked()
                            {
                                dismiss_banner = true;
                            }
                        },
                        |ui| {
                            if active {
                                ui.spinner();
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(banner_text)
                                        .size(12.0)
                                        .color(t.text_primary),
                                )
                                .truncate(),
                            )
                            .on_hover_text(banner_text);
                        },
                    );
                    left_rect = lr;
                    right_rect = rr;
                });
            paint_elevated_card_bg(
                ui.painter(),
                slot,
                br.response.rect,
                cr,
                t.card_bg,
                banner_stroke,
                Some((t.shadow_color, 10, [0, 2])),
            );
        });
    (cancel_mobile, dismiss_banner, left_rect, right_rect)
}

fn render_update_available_banner(
    ui: &mut egui::Ui,
    release: &UpdateReleaseInfo,
    state: &UpdateUiState,
    t: &ThemeSpec,
) -> (bool, bool, Rect, Rect) {
    let mut open_modal = false;
    let mut dismiss = false;
    let mut left_rect = Rect::NOTHING;
    let mut right_rect = Rect::NOTHING;

    let cta_text = match state {
        UpdateUiState::Downloading { downloaded, total } if *total > 0 => {
            let pct = ((*downloaded as f32 / *total as f32) * 100.0).round() as u32;
            format!("Đang tải {pct}%")
        }
        UpdateUiState::Downloading { .. } => "Đang tải...".to_string(),
        UpdateUiState::ReadyToInstall { .. } => "Cài đặt ngay".to_string(),
        _ => "Xem & Cập nhật".to_string(),
    };

    let banner_stroke = Stroke::new(
        1.2_f32,
        Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 150),
    );
    Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin::symmetric(16, 4))
        .show(ui, |ui| {
            let cr = CornerRadius::same(12);
            let slot = ui.painter().add(Shape::Noop);
            let br = Frame::new()
                .fill(Color32::TRANSPARENT)
                .corner_radius(cr)
                .inner_margin(Margin::symmetric(14, 7))
                .show(ui, |ui| {
                    let (lr, rr) = render_right_action_row(
                        ui,
                        28.0,
                        |ui| {
                            if paint_pill_button(ui, "Để sau", false, CornerRadius::same(9), t)
                                .clicked()
                            {
                                dismiss = true;
                            }
                            if paint_pill_button(
                                ui,
                                &cta_text,
                                true,
                                CornerRadius::same(9),
                                t,
                            )
                            .clicked()
                            {
                                open_modal = true;
                            }
                        },
                        |ui| {
                            let dot_rect = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover()).0;
                            ui.painter().circle_filled(dot_rect.center(), 4.0, t.accent);
                            let summary = if release.short_highlight.is_empty() {
                                format!("Có bản cập nhật mới LVZ v{}", release.version)
                            } else {
                                format!(
                                    "Có bản mới LVZ v{}: {}",
                                    release.version, release.short_highlight
                                )
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&summary)
                                        .size(12.0)
                                        .strong()
                                        .color(t.text_primary),
                                )
                                .truncate(),
                            )
                            .on_hover_text(format!("LVZ v{} — {}", release.version, release.title));
                        },
                    );
                    left_rect = lr;
                    right_rect = rr;
                });
            paint_elevated_card_bg(
                ui.painter(),
                slot,
                br.response.rect,
                cr,
                t.card_bg,
                banner_stroke,
                Some((t.shadow_color, 10, [0, 2])),
            );
        });
    (open_modal, dismiss, left_rect, right_rect)
}

fn render_history_context_banner(ui: &mut egui::Ui, t: &ThemeSpec) -> (bool, Rect, Rect) {
    let mut jump_latest = false;
    let mut left_rect = Rect::NOTHING;
    let mut right_rect = Rect::NOTHING;
    let label = "Đang xem ngữ cảnh lịch sử cũ (đã tải quanh kết quả tìm kiếm)";
    Frame::new()
        .fill(Color32::TRANSPARENT)
        .inner_margin(Margin::symmetric(16, 4))
        .show(ui, |ui| {
            let cr = CornerRadius::same(12);
            let slot = ui.painter().add(Shape::Noop);
            let hr = Frame::new()
                .fill(Color32::TRANSPARENT)
                .corner_radius(cr)
                .inner_margin(Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    let (lr, rr) = render_right_action_row(
                        ui,
                        28.0,
                        |ui| {
                            if paint_pill_button(
                                ui,
                                "Về tin nhắn mới nhất",
                                true,
                                CornerRadius::same(9),
                                t,
                            )
                            .clicked()
                            {
                                jump_latest = true;
                            }
                        },
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(label)
                                        .size(12.0)
                                        .color(t.text_primary),
                                )
                                .truncate(),
                            )
                            .on_hover_text(label);
                        },
                    );
                    left_rect = lr;
                    right_rect = rr;
                });
            paint_elevated_card_bg(
                ui.painter(),
                slot,
                hr.response.rect,
                cr,
                t.card_bg,
                Stroke::new(1.2_f32, t.accent),
                Some((t.shadow_color, 8, [0, 2])),
            );
        });
    (jump_latest, left_rect, right_rect)
}

fn render_staged_photo_banner(
    ui: &mut egui::Ui,
    staged: &StagedPhoto,
    t: &ThemeSpec,
) -> (bool, Rect, Rect) {
    let mut clear_staged = false;
    let mut left_rect = Rect::NOTHING;
    let mut right_rect = Rect::NOTHING;
    Frame::new()
        .fill(t.input_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(t.widget_radius))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let (lr, rr) = render_right_action_row(
                ui,
                56.0,
                |ui| {
                    if paint_pill_button(ui, "Xóa", false, CornerRadius::same(8), t).clicked() {
                        clear_staged = true;
                    }
                },
                |ui| {
                    ui.image((staged.preview_tex.id(), Vec2::splat(56.0)));
                    let txt_w = ui.available_width().max(40.0);
                    ui.vertical(|ui| {
                        ui.set_max_width(txt_w);
                        let title = format!("{} ({}×{})", staged.filename, staged.width, staged.height);
                        ui.add(
                            egui::Label::new(RichText::new(&title).size(12.0).strong())
                                .truncate(),
                        )
                        .on_hover_text(title);
                        ui.add(
                            egui::Label::new(
                                RichText::new("Nhập chú thích (tùy chọn) rồi nhấn Enter/Gửi")
                                    .size(11.0)
                                    .color(t.text_muted),
                            )
                            .truncate(),
                        );
                    });
                },
            );
            left_rect = lr;
            right_rect = rr;
        });
    (clear_staged, left_rect, right_rect)
}

fn render_right_action_row(
    ui: &mut egui::Ui,
    row_h: f32,
    add_right: impl FnOnce(&mut egui::Ui),
    add_left: impl FnOnce(&mut egui::Ui),
) -> (Rect, Rect) {
    let row_w = ui.available_width().max(80.0);
    let mut right_rect = Rect::NOTHING;
    let mut left_rect = Rect::NOTHING;
    ui.allocate_ui_with_layout(
        Vec2::new(row_w, row_h),
        Layout::right_to_left(Align::Center),
        |ui| {
            let r_resp = ui.scope(|ui| {
                add_right(ui);
            });
            right_rect = r_resp.response.rect;
            let left_w = ui.available_width().max(0.0);
            if left_w >= 8.0 {
                let l_resp = ui.allocate_ui_with_layout(
                    Vec2::new(left_w, row_h),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_max_width(left_w);
                        add_left(ui);
                    },
                );
                left_rect = l_resp.response.rect;
            }
        },
    );
    (left_rect, right_rect)
}

fn paint_segmented_tabs<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    value: &mut T,
    items: &[(T, &str)],
    equal_width: bool,
    t: &ThemeSpec,
) -> bool {
    let mut changed = false;
    let outer_r = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 11 });
    let inner_r = CornerRadius::same(if t.widget_radius <= 4 { 3 } else { 8 });
    Frame::new()
        .fill(t.input_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(outer_r)
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            let gap = 3.0_f32;
            let avail_w = ui.available_width().max(80.0);
            let eq_w = if items.is_empty() {
                40.0
            } else {
                ((avail_w - gap * (items.len().saturating_sub(1) as f32)) / items.len() as f32)
                    .max(28.0)
            };
            let needed_w: f32 = if equal_width || items.is_empty() {
                avail_w
            } else {
                let sum: f32 = items
                    .iter()
                    .map(|&(_, label)| {
                        let g = ui.painter().layout_no_wrap(
                            label.to_string(),
                            FontId::proportional(11.5),
                            t.text_muted,
                        );
                        (g.size().x + 16.0).max(40.0)
                    })
                    .sum();
                sum + gap * (items.len().saturating_sub(1) as f32)
            };
            let mut render_tabs = |ui: &mut egui::Ui| {
                for &(item_val, label) in items {
                    let is_active = *value == item_val;
                    let text_col = if is_active { t.accent } else { t.text_muted };
                    let galley = ui.painter().layout_no_wrap(
                        label.to_string(),
                        FontId::proportional(11.5),
                        text_col,
                    );
                    let w = if equal_width {
                        eq_w
                    } else {
                        (galley.size().x + 16.0).max(40.0)
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
                    let hovered = resp.hovered();
                    if is_active {
                        paint_soft_shadow(ui.painter(), rect, inner_r, t.shadow_color, 6, [0, 1]);
                        ui.painter().rect(
                            rect,
                            inner_r,
                            t.card_bg,
                            Stroke::new(1.0_f32, t.border),
                            StrokeKind::Inside,
                        );
                    } else if hovered {
                        ui.painter()
                            .rect_filled(rect, inner_r, t.sidebar_item_hover);
                    }
                    let final_col = if is_active {
                        t.accent
                    } else if hovered {
                        t.text_primary
                    } else {
                        t.text_muted
                    };
                    let final_galley = ui.painter().layout_no_wrap(
                        label.to_string(),
                        FontId::proportional(11.5),
                        final_col,
                    );
                    ui.painter().galley(
                        rect.center() - final_galley.size() * 0.5,
                        final_galley,
                        final_col,
                    );
                    if resp.clicked() && *value != item_val {
                        *value = item_val;
                        changed = true;
                    }
                }
            };
            if !equal_width && (avail_w < 360.0 || needed_w > avail_w) {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::splat(gap);
                    render_tabs(ui);
                });
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    render_tabs(ui);
                });
            }
        });
    changed
}

fn paint_ghost_chip(
    ui: &mut egui::Ui,
    label: &str,
    text_color: Color32,
    hover_bg: Color32,
    radius: u8,
) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(11.0),
        text_color,
    );
    let size = Vec2::new((galley.size().x + 10.0).max(18.0), 18.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(radius.min(7)), hover_bg);
    }
    ui.painter()
        .galley(rect.center() - galley.size() * 0.5, galley, text_color);
    resp
}

fn paint_elevated_card_bg(
    painter: &egui::Painter,
    slot: egui::layers::ShapeIdx,
    rect: Rect,
    radius: CornerRadius,
    fill: Color32,
    border: Stroke,
    shadow: Option<(Color32, u8, [i8; 2])>,
) {
    let mut shapes = Vec::with_capacity(3);
    if let Some((col, blur, offset)) = shadow {
        if let Some(s) = soft_shadow_shape(rect, radius, col, blur, offset) {
            shapes.push(s);
        }
    }
    shapes.push(Shape::rect_filled(rect, radius, fill));
    if border.width > 0.0 && border.color != Color32::TRANSPARENT {
        shapes.push(Shape::rect_stroke(rect, radius, border, StrokeKind::Inside));
    }
    painter.set(slot, Shape::Vec(shapes));
}

#[allow(clippy::too_many_arguments)]
fn paint_gradient_card_bg(
    painter: &egui::Painter,
    slot: egui::layers::ShapeIdx,
    rect: Rect,
    radius: CornerRadius,
    stops: &[(f32, Color32)],
    axis: GradientAxis,
    border: Option<Stroke>,
    shadow: Option<(Color32, u8, [i8; 2])>,
) {
    let mut shapes = Vec::with_capacity(3);
    if let Some((col, blur, offset)) = shadow {
        if let Some(s) = soft_shadow_shape(rect, radius, col, blur, offset) {
            shapes.push(s);
        }
    }
    shapes.extend(rounded_gradient_shapes(rect, radius, stops, axis, border));
    painter.set(slot, Shape::Vec(shapes));
}

fn paint_rail_icon_btn(
    ui: &mut egui::Ui,
    icon: RailIcon,
    tooltip: &str,
    active: bool,
    t: &ThemeSpec,
) -> bool {
    let size = Vec2::splat(42.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hovered = resp.hovered();
    let cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 12 });

    let fg = if active {
        if t.has_gradients {
            paint_soft_shadow(ui.painter(), rect, cr, t.shadow_color, 10, [0, 3]);
            paint_rounded_gradient(
                ui.painter(),
                rect,
                cr,
                &t.accent_stops(),
                GradientAxis::Diagonal,
                if t.has_prism_accents {
                    Some(Stroke::new(1.0_f32, t.rail_icon_active_fg))
                } else {
                    None
                },
            );
            let pill = Rect::from_min_size(
                Pos2::new(rect.left() - 8.0, rect.center().y - 10.0),
                Vec2::new(3.0, 20.0),
            );
            ui.painter()
                .rect_filled(pill, CornerRadius::same(2), t.accent);
            t.accent_fg
        } else {
            ui.painter()
                .rect_filled(rect, cr, t.rail_icon_active_bg);
            t.rail_icon_active_fg
        }
    } else {
        if hovered {
            ui.painter().rect_filled(rect, cr, t.rail_icon_hover_bg);
        }
        t.rail_icon_fg
    };

    let c = rect.center();
    let stroke = Stroke::new(1.8_f32, fg);
    let p = ui.painter();

    match icon {
        RailIcon::Search => {
            p.circle_stroke(c + Vec2::new(-2.0, -2.0), 6.5, stroke);
            p.line_segment(
                [c + Vec2::new(2.7, 2.7), c + Vec2::new(8.0, 8.0)],
                Stroke::new(2.1_f32, fg),
            );
        }
        RailIcon::Chat => {
            let box_r = Rect::from_center_size(c + Vec2::new(0.0, -1.0), Vec2::new(18.0, 14.0));
            p.rect_stroke(box_r, CornerRadius::same(4), stroke, egui::StrokeKind::Middle);
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, box_r.bottom()),
                    Pos2::new(c.x - 6.0, box_r.bottom() + 4.0),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 6.0, box_r.bottom() + 4.0),
                    Pos2::new(c.x + 1.0, box_r.bottom()),
                ],
                stroke,
            );
        }
        RailIcon::Friends => {
            p.circle_stroke(c + Vec2::new(0.0, -4.5), 4.0, stroke);
            p.line_segment(
                [
                    Pos2::new(c.x - 7.5, c.y + 8.0),
                    Pos2::new(c.x - 5.5, c.y + 2.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 5.5, c.y + 2.5),
                    Pos2::new(c.x + 5.5, c.y + 2.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 5.5, c.y + 2.5),
                    Pos2::new(c.x + 7.5, c.y + 8.0),
                ],
                stroke,
            );
        }
        RailIcon::Groups => {
            p.circle_stroke(c + Vec2::new(-4.0, -4.0), 3.2, stroke);
            p.circle_stroke(c + Vec2::new(4.5, -3.5), 2.8, stroke);
            p.line_segment(
                [
                    Pos2::new(c.x - 10.0, c.y + 7.5),
                    Pos2::new(c.x - 6.0, c.y + 2.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 6.0, c.y + 2.5),
                    Pos2::new(c.x + 1.5, c.y + 2.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 1.5, c.y + 2.5),
                    Pos2::new(c.x + 3.5, c.y + 7.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 3.0, c.y + 2.5),
                    Pos2::new(c.x + 8.5, c.y + 2.5),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 8.5, c.y + 2.5),
                    Pos2::new(c.x + 10.0, c.y + 7.5),
                ],
                stroke,
            );
        }
        RailIcon::AddAccount => {
            p.line_segment([c + Vec2::new(-7.0, 0.0), c + Vec2::new(7.0, 0.0)], Stroke::new(2.2_f32, fg));
            p.line_segment([c + Vec2::new(0.0, -7.0), c + Vec2::new(0.0, 7.0)], Stroke::new(2.2_f32, fg));
        }
        RailIcon::Sync => {
            p.circle_stroke(c, 7.5, stroke);
            p.line_segment(
                [c + Vec2::new(5.0, -7.0), c + Vec2::new(8.5, -2.5)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(8.5, -2.5), c + Vec2::new(4.0, -1.5)],
                stroke,
            );
        }
        RailIcon::Update { has_update } => {
            p.line_segment([c + Vec2::new(0.0, -8.5), c + Vec2::new(0.0, 2.5)], stroke);
            p.line_segment([c + Vec2::new(-4.0, -1.5), c + Vec2::new(0.0, 2.5)], stroke);
            p.line_segment([c + Vec2::new(4.0, -1.5), c + Vec2::new(0.0, 2.5)], stroke);
            p.line_segment([c + Vec2::new(-7.5, 4.0), c + Vec2::new(-7.5, 7.5)], stroke);
            p.line_segment([c + Vec2::new(-7.5, 7.5), c + Vec2::new(7.5, 7.5)], stroke);
            p.line_segment([c + Vec2::new(7.5, 4.0), c + Vec2::new(7.5, 7.5)], stroke);
            if has_update {
                let dot_pos = c + Vec2::new(10.0, -9.5);
                p.circle_filled(dot_pos, 4.0, Color32::from_rgb(239, 68, 68));
                p.circle_stroke(dot_pos, 4.0, Stroke::new(1.5_f32, t.rail_bg));
            }
        }
        RailIcon::Bell(enabled) => {
            p.line_segment([c + Vec2::new(-6.0, 4.0), c + Vec2::new(6.0, 4.0)], stroke);
            p.line_segment([c + Vec2::new(-5.0, 4.0), c + Vec2::new(-4.0, -4.0)], stroke);
            p.line_segment([c + Vec2::new(5.0, 4.0), c + Vec2::new(4.0, -4.0)], stroke);
            p.line_segment([c + Vec2::new(-4.0, -4.0), c + Vec2::new(4.0, -4.0)], stroke);
            p.circle_filled(c + Vec2::new(0.0, 6.5), 1.6, fg);
            if !enabled {
                p.line_segment(
                    [c + Vec2::new(-7.5, -7.5), c + Vec2::new(7.5, 7.5)],
                    Stroke::new(2.0_f32, t.error_fg),
                );
            }
        }
        RailIcon::Theme => {
            let pts = [
                c + Vec2::new(0.0, -9.0),
                c + Vec2::new(8.5, 0.0),
                c + Vec2::new(0.0, 9.0),
                c + Vec2::new(-8.5, 0.0),
            ];
            for i in 0..4 {
                p.line_segment([pts[i], pts[(i + 1) % 4]], stroke);
            }
            p.circle_filled(c, 2.3, fg);
            let dot_pos = c + Vec2::new(9.5, -8.5);
            p.circle_filled(dot_pos, 3.0, t.badge_bg);
            p.circle_stroke(dot_pos, 3.0, Stroke::new(1.0_f32, t.rail_bg));
        }
        RailIcon::Log => {
            let box_r = Rect::from_center_size(c, Vec2::new(18.0, 14.0));
            p.rect_stroke(box_r, CornerRadius::same(3), stroke, egui::StrokeKind::Middle);
            p.line_segment(
                [c + Vec2::new(-5.0, -3.0), c + Vec2::new(-2.0, 0.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(-2.0, 0.0), c + Vec2::new(-5.0, 3.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(0.5, 3.0), c + Vec2::new(5.5, 3.0)],
                stroke,
            );
        }
        RailIcon::Logout => {
            p.line_segment(
                [c + Vec2::new(-7.0, -7.0), c + Vec2::new(0.0, -7.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(-7.0, -7.0), c + Vec2::new(-7.0, 7.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(-7.0, 7.0), c + Vec2::new(0.0, 7.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(-2.0, 0.0), c + Vec2::new(8.0, 0.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(4.5, -3.5), c + Vec2::new(8.0, 0.0)],
                stroke,
            );
            p.line_segment(
                [c + Vec2::new(4.5, 3.5), c + Vec2::new(8.0, 0.0)],
                stroke,
            );
        }
    }

    let clicked = resp.clicked();
    resp.on_hover_text(tooltip);
    clicked
}

fn load_lvz_logo_frames(ctx: &egui::Context) -> Vec<TextureHandle> {
    const FRAMES: [&[u8]; 6] = [
        include_bytes!("../assets/lvz_anim_0.png"),
        include_bytes!("../assets/lvz_anim_1.png"),
        include_bytes!("../assets/lvz_anim_2.png"),
        include_bytes!("../assets/lvz_anim_3.png"),
        include_bytes!("../assets/lvz_anim_4.png"),
        include_bytes!("../assets/lvz_anim_5.png"),
    ];
    FRAMES
        .iter()
        .enumerate()
        .filter_map(|(idx, bytes)| {
            let img = image::load_from_memory(bytes).ok()?.to_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            let color_img = ColorImage::from_rgba_unmultiplied(size, img.as_raw());
            Some(ctx.load_texture(
                format!("lvz-logo-anim-{idx}"),
                color_img,
                TextureOptions::NEAREST,
            ))
        })
        .collect()
}

fn add_system_font(
    fonts: &mut FontDefinitions,
    key: &str,
    path: &str,
    ttc_index: u32,
    prepend_proportional: bool,
) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let mut fd = FontData::from_owned(bytes);
    fd.index = ttc_index;
    fonts.font_data.insert(key.to_owned(), fd.into());
    if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
        if prepend_proportional {
            fam.insert(0, key.to_owned());
        } else {
            fam.push(key.to_owned());
        }
    }
    if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
        fam.push(key.to_owned());
    }
    true
}

fn install_system_fonts(ctx: &egui::Context, load_cjk: bool, load_hangul: bool) {
    let mut fonts = FontDefinitions::default();
    for path in [
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arial.ttf",
        r"C:\Windows\Fonts\tahoma.ttf",
    ] {
        if add_system_font(&mut fonts, "vn_system_font", path, 0, true) {
            break;
        }
    }
    let _ = add_system_font(
        &mut fonts,
        "win_symbol_font",
        r"C:\Windows\Fonts\seguisym.ttf",
        0,
        false,
    );
    let _ = add_system_font(
        &mut fonts,
        "win_emoji_font",
        r"C:\Windows\Fonts\seguiemj.ttf",
        0,
        false,
    );
    if load_cjk {
        for path in [
            r"C:\Windows\Fonts\msyhl.ttc",
            r"C:\Windows\Fonts\msyh.ttc",
            r"C:\Windows\Fonts\simsun.ttc",
            r"C:\Windows\Fonts\msgothic.ttc",
        ] {
            if add_system_font(&mut fonts, "win_cjk_font", path, 0, false) {
                break;
            }
        }
    }
    if load_hangul {
        let _ = add_system_font(
            &mut fonts,
            "win_hangul_font",
            r"C:\Windows\Fonts\malgun.ttf",
            0,
            false,
        );
    }
    ctx.set_fonts(fonts);
}

fn format_search_ts(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let secs = if ts_ms > 10_000_000_000 {
        ts_ms / 1000
    } else {
        ts_ms
    };
    let Some(dt) = Local.timestamp_opt(secs, 0).single() else {
        return String::new();
    };
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("%H:%M").to_string()
    } else if dt.year() == now.year() {
        dt.format("%d/%m %H:%M").to_string()
    } else {
        dt.format("%d/%m/%y %H:%M").to_string()
    }
}

fn is_local_media_url(u: &str) -> bool {
    u.trim().to_ascii_lowercase().starts_with("local://")
}

fn is_visual_media_msg(m: &ChatMessage) -> bool {
    is_photo_msg_type(&m.msg_type) || is_video_msg_type(&m.msg_type)
}

fn is_http_candidate(u: &str, failed: &HashSet<String>) -> bool {
    let trimmed = u.trim();
    if trimmed.is_empty() || failed.contains(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

fn is_jxl_url(u: &str) -> bool {
    let trimmed = u.trim();
    let lower = trimmed.to_ascii_lowercase();
    let base = lower.split(['?', '#']).next().unwrap_or(lower.as_str());
    base.ends_with(".jxl") || base.contains("/jxl/") || base.ends_with("/jxl")
}

#[cfg_attr(not(test), allow(dead_code))]
fn best_preview_thumb_url<'a>(m: &'a ChatMessage, failed: &HashSet<String>) -> &'a str {
    best_preview_thumb_url_in_cache(m, failed, None)
}

fn best_preview_thumb_url_in_cache<'a>(
    m: &'a ChatMessage,
    failed: &HashSet<String>,
    media_textures: Option<&HashMap<String, (TextureHandle, Vec2)>>,
) -> &'a str {
    let thumb = m.thumb_url.trim();
    let file = m.file_url.trim();
    let is_vid = is_video_msg_type(&m.msg_type);
    if is_local_media_url(thumb) && media_textures.is_some_and(|mt| mt.contains_key(thumb)) {
        return thumb;
    }
    // Pass 1: prefer directly decodable non-JXL URLs.
    if is_http_candidate(thumb, failed) && !is_jxl_url(thumb) {
        return thumb;
    }
    if !is_vid && is_http_candidate(file, failed) && !is_jxl_url(file) {
        return file;
    }
    // Pass 2: allow .jxl URLs so protocol::fetch_and_decode_image resolves their /jpg/ CDN variant.
    if is_http_candidate(thumb, failed) {
        return thumb;
    }
    if !is_vid && is_http_candidate(file, failed) {
        return file;
    }
    if !is_vid && is_local_media_url(file) && media_textures.is_some_and(|mt| mt.contains_key(file)) {
        return file;
    }
    ""
}

fn cover_uv_rect(tex_size: Vec2, target_size: Vec2) -> Rect {
    if tex_size.x <= 0.0 || tex_size.y <= 0.0 || target_size.x <= 0.0 || target_size.y <= 0.0 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }
    let tex_aspect = tex_size.x / tex_size.y;
    let dst_aspect = target_size.x / target_size.y;
    if (tex_aspect - dst_aspect).abs() < 1e-3 {
        return Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
    }
    if tex_aspect > dst_aspect {
        let keep_w = (dst_aspect / tex_aspect).clamp(0.05, 1.0);
        let pad_x = (1.0 - keep_w) * 0.5;
        Rect::from_min_max(Pos2::new(pad_x, 0.0), Pos2::new(1.0 - pad_x, 1.0))
    } else {
        let keep_h = (tex_aspect / dst_aspect).clamp(0.05, 1.0);
        let pad_y = (1.0 - keep_h) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, pad_y), Pos2::new(1.0, 1.0 - pad_y))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ImageFailKind {
    Expired,
    TransientError,
}

fn classify_image_failure(reason: &str) -> ImageFailKind {
    let low = reason.to_ascii_lowercase();
    if low.contains("http 404")
        || low.contains("http 410")
        || low.contains("404 not found")
        || low.contains("410 gone")
        || low.contains("failed to lookup")
        || low.contains("dns error")
        || low.contains("no such host")
    {
        ImageFailKind::Expired
    } else {
        ImageFailKind::TransientError
    }
}

fn item_failure_reason<'a>(
    item: &ChatMessage,
    failed_reasons: &'a HashMap<String, String>,
) -> Option<&'a str> {
    let thumb = item.thumb_url.trim();
    if !thumb.is_empty() {
        if let Some(reason) = failed_reasons.get(thumb) {
            return Some(reason.as_str());
        }
    }
    let file = item.file_url.trim();
    if !file.is_empty() {
        if let Some(reason) = failed_reasons.get(file) {
            return Some(reason.as_str());
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn paint_media_thumb_box(
    ui: &mut egui::Ui,
    rect: Rect,
    item: &ChatMessage,
    selected_border: bool,
    media_textures: &HashMap<String, (TextureHandle, Vec2)>,
    failed_images: &HashSet<String>,
    failed_reasons: &HashMap<String, String>,
    t: &ThemeSpec,
    queue_media: &mut Vec<String>,
) {
    let thumb_u = best_preview_thumb_url_in_cache(item, failed_images, Some(media_textures));
    let is_vid = is_video_msg_type(&item.msg_type);
    if !thumb_u.is_empty()
        && is_safe_http_url(thumb_u)
        && !media_textures.contains_key(thumb_u)
        && ui.is_rect_visible(rect.expand(180.0))
    {
        queue_media.push(thumb_u.to_string());
    }
    let thumb_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 10 });
    ui.painter().rect_filled(rect, thumb_cr, t.card_bg);
    if let Some((tex, sz)) = media_textures.get(thumb_u) {
        let uv = cover_uv_rect(*sz, rect.size());
        ui.painter().image(tex.id(), rect, uv, Color32::WHITE);
    } else {
        let placeholder = if is_vid {
            "▶ Video"
        } else if thumb_u.is_empty() {
            match item_failure_reason(item, failed_reasons).map(classify_image_failure) {
                Some(ImageFailKind::Expired) => "Hết hạn",
                Some(ImageFailKind::TransientError) => "Lỗi tải",
                None => "Ảnh lỗi",
            }
        } else {
            "Đang tải..."
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            placeholder,
            egui::FontId::proportional(11.0),
            t.text_muted,
        );
    }
    if is_vid {
        let badge_r = Rect::from_min_size(rect.max - Vec2::new(24.0, 18.0), Vec2::new(20.0, 14.0));
        ui.painter().rect_filled(
            badge_r,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(0, 0, 0, 165),
        );
        ui.painter().text(
            badge_r.center(),
            egui::Align2::CENTER_CENTER,
            "▶",
            egui::FontId::proportional(10.0),
            Color32::WHITE,
        );
    }
    let stroke = if selected_border {
        Stroke::new(2.0_f32, t.accent)
    } else {
        Stroke::new(1.0_f32, t.border)
    };
    ui.painter()
        .rect_stroke(rect, thumb_cr, stroke, egui::StrokeKind::Inside);
}

struct MediaCardAction {
    open_preview: bool,
    retry_media: bool,
    jump_msg: bool,
    #[cfg_attr(not(test), allow(dead_code))]
    footer_ts_rect: Rect,
    #[cfg_attr(not(test), allow(dead_code))]
    footer_btn_rect: Rect,
}

#[allow(clippy::too_many_arguments)]
fn render_media_search_card(
    ui: &mut egui::Ui,
    msg: &ChatMessage,
    title: &str,
    card_w: f32,
    selected: bool,
    media_textures: &HashMap<String, (TextureHandle, Vec2)>,
    failed_images: &HashSet<String>,
    failed_reasons: &HashMap<String, String>,
    t: &ThemeSpec,
    queue_media: &mut Vec<String>,
) -> MediaCardAction {
    let mut act = MediaCardAction {
        open_preview: false,
        retry_media: false,
        jump_msg: false,
        footer_ts_rect: Rect::NOTHING,
        footer_btn_rect: Rect::NOTHING,
    };
    let inner_w = (card_w - 8.0).max(60.0);
    let card_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 10 });
    let card_stroke = if selected {
        Stroke::new(1.5_f32, t.accent)
    } else {
        Stroke::new(1.0_f32, t.border)
    };
    let thumb_u = best_preview_thumb_url_in_cache(msg, failed_images, Some(media_textures));
    let is_vid = is_video_msg_type(&msg.msg_type);
    let has_any_http = is_safe_http_url(&msg.thumb_url) || is_safe_http_url(&msg.file_url);
    let fail_reason = if thumb_u.is_empty() {
        item_failure_reason(msg, failed_reasons)
    } else {
        None
    };
    let is_failed_photo = !is_vid && thumb_u.is_empty() && has_any_http;
    let is_failed_video_thumb = is_vid && thumb_u.is_empty() && has_any_http;
    let slot = ui.painter().add(Shape::Noop);
    let card_resp = Frame::new()
        .fill(Color32::TRANSPARENT)
        .corner_radius(card_cr)
        .inner_margin(Margin::same(5))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            let (rect, resp) =
                ui.allocate_exact_size(Vec2::new(inner_w, 82.0), Sense::click());
            paint_media_thumb_box(
                ui,
                rect,
                msg,
                selected,
                media_textures,
                failed_images,
                failed_reasons,
                t,
                queue_media,
            );
            resp.context_menu(|ui| {
                if is_failed_photo {
                    if ui.button("Thử tải lại ảnh").clicked() {
                        act.retry_media = true;
                        ui.close_menu();
                    }
                } else if is_vid {
                    if ui.button("Mở video").clicked() {
                        act.open_preview = true;
                        ui.close_menu();
                    }
                    if is_failed_video_thumb
                        && ui.button("Thử tải lại ảnh xem trước").clicked()
                    {
                        act.retry_media = true;
                        ui.close_menu();
                    }
                } else if ui.button("Xem ảnh phóng to").clicked() {
                    act.open_preview = true;
                    ui.close_menu();
                }
                if !msg.msg_id.is_empty()
                    && !msg.msg_id.starts_with("cloud-")
                    && ui.button("Nhảy tới tin nhắn").clicked()
                {
                    act.jump_msg = true;
                    ui.close_menu();
                }
            });
            if resp.clicked() {
                if is_failed_photo
                    || (is_failed_video_thumb && !is_safe_http_url(&msg.file_url))
                {
                    act.retry_media = true;
                } else {
                    act.open_preview = true;
                }
            } else if is_failed_photo {
                let reason = fail_reason.unwrap_or("Không tải được ảnh");
                let tip = if classify_image_failure(reason) == ImageFailKind::Expired {
                    format!(
                        "{title}\n{} • Ảnh đã hết hạn trên máy chủ Zalo (HTTP 404) • Nhấp để thử lại",
                        format_search_ts(msg.timestamp_ms)
                    )
                } else {
                    format!(
                        "{title}\n{} • Lỗi tải ảnh: {reason} • Nhấp để thử tải lại",
                        format_search_ts(msg.timestamp_ms)
                    )
                };
                resp.on_hover_text(tip);
            } else if is_failed_video_thumb {
                resp.on_hover_text(format!(
                    "{title}\n{} • Lỗi tải ảnh xem trước video (nhấp để mở video, chuột phải để thử tải lại)",
                    format_search_ts(msg.timestamp_ms)
                ));
            } else {
                resp.on_hover_text(format!(
                    "{}\n{} • Nhấp để phóng to, chuột phải để nhảy tới tin",
                    title,
                    format_search_ts(msg.timestamp_ms)
                ));
            }
            ui.add_space(3.0);
            ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .size(10.5)
                        .strong()
                        .color(t.text_primary),
                )
                .truncate(),
            );
            let (ts_rect, btn_rect) = render_right_action_row(
                ui,
                18.0,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if !msg.msg_id.is_empty()
                        && !msg.msg_id.starts_with("cloud-")
                        && paint_ghost_chip(ui, "Tới tin", t.accent, t.sidebar_item_hover, 6)
                            .on_hover_text("Nhảy tới đúng tin nhắn này trong hội thoại")
                            .clicked()
                    {
                        act.jump_msg = true;
                    }
                },
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format_search_ts(msg.timestamp_ms))
                                .size(9.5)
                                .color(t.text_muted),
                        )
                        .truncate(),
                    );
                },
            );
            act.footer_ts_rect = ts_rect;
            act.footer_btn_rect = btn_rect;
        });
    paint_elevated_card_bg(
        ui.painter(),
        slot,
        card_resp.response.rect,
        card_cr,
        t.card_bg,
        card_stroke,
        if selected {
            Some((t.shadow_color, 8, [0, 2]))
        } else {
            None
        },
    );
    act
}

fn format_ts(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let secs = if ts_ms > 10_000_000_000 {
        ts_ms / 1000
    } else {
        ts_ms
    };
    Local
        .timestamp_opt(secs, 0)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

struct ConvListRenderOutput {
    #[cfg_attr(not(test), allow(dead_code))]
    panel_rect: Rect,
    to_fetch_avatars: Vec<String>,
    clicked_conv: Option<String>,
    open_global_search: bool,
    open_ai_settings: bool,
    toggle_pin: Option<(String, bool)>,
    toggle_unread: Option<(String, bool)>,
    toggle_mute: Option<String>,
    open_info: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
struct CallHeaderState {
    can_call: bool,
    is_group: bool,
    available: bool,
    in_call: bool,
}

struct ChatHeaderActions {
    mobile_sync: bool,
    full_resync: bool,
    refresh: bool,
    test_notify: bool,
    toggle_search: bool,
    toggle_info: bool,
    start_audio_call: bool,
    start_video_call: bool,
    open_ai_workspace: bool,
    open_ai_settings: bool,
    ai_summarize_conv: bool,
    ai_translate_conv_vi: bool,
    ai_translate_conv_en: bool,
    open_pin_settings: bool,
    lock_now: bool,
    left_rect: Rect,
    right_rect: Rect,
    #[cfg_attr(not(test), allow(dead_code))]
    sync_btn_rect: Rect,
}

fn parse_ai_req_id_from_msg_id(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("ai_u_")?;
    let first = rest.split('_').next()?;
    first.parse::<u64>().ok()
}

fn build_suggested_attachment_name(m: &ChatMessage) -> String {
    let mut s = m.content.trim();
    if let Some(rest) = s.strip_prefix("[Tệp]") {
        s = rest.trim();
    }
    if s.ends_with(')') {
        if let Some(idx) = s.rfind(" (") {
            let tail = &s[idx + 2..s.len() - 1];
            if tail.contains(" B")
                || tail.contains(" KB")
                || tail.contains(" MB")
                || tail.contains(" GB")
            {
                s = s[..idx].trim();
            }
        }
    }
    if !s.is_empty()
        && !matches!(s, "Tệp đính kèm" | "File" | "[Tệp]")
        && !s.starts_with("http://")
        && !s.starts_with("https://")
    {
        let cleaned = sanitize_windows_filename(s);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    String::new()
}

fn has_plausible_file_extension(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    std::path::Path::new(trimmed)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| !ext.is_empty() && ext.len() <= 10 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn extract_zalo_file_display_name(m: &ChatMessage) -> String {
    let mut s = m.content.trim();
    if let Some(rest) = s.strip_prefix("[Tệp]") {
        s = rest.trim();
    }
    if s.ends_with(')') {
        if let Some(idx) = s.rfind(" (") {
            let tail = &s[idx + 2..s.len() - 1];
            if tail.contains(" B")
                || tail.contains(" KB")
                || tail.contains(" MB")
                || tail.contains(" GB")
            {
                s = s[..idx].trim();
            }
        }
    }
    if !s.is_empty() {
        return s.to_string();
    }
    url::Url::parse(m.file_url.trim())
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut seg| seg.next_back())
                .map(str::to_string)
        })
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "zalo_file.bin".to_string())
}

fn ai_mode_badge_label(mode: &str) -> &str {
    match mode {
        "chat" => "Chat AI",
        "web_search" => "Tìm Web",
        "generate_image" => "Tạo ảnh",
        "read_file" => "Đọc/Tóm tắt File",
        "translate_file" => "Dịch File",
        "create_file" => "Xuất File",
        "summarize_chat" => "Tóm tắt Chat",
        "translate_chat" => "Dịch Chat",
        _ => "AI",
    }
}

fn ai_gradient_border_stops(t: ThemeSpec) -> Vec<(f32, Color32)> {
    if t.is_dark || t.has_prism_accents {
        vec![
            (0.0, Color32::from_rgb(56, 189, 248)),
            (0.33, Color32::from_rgb(129, 140, 248)),
            (0.66, Color32::from_rgb(45, 212, 191)),
            (1.0, Color32::from_rgb(245, 158, 11)),
        ]
    } else {
        vec![
            (0.0, Color32::from_rgb(108, 92, 231)),
            (0.5, Color32::from_rgb(217, 70, 239)),
            (1.0, Color32::from_rgb(14, 165, 233)),
        ]
    }
}

fn paint_ai_sidebar_card(
    ui: &mut egui::Ui,
    ai_card: &AiSidebarCardState,
    is_sel: bool,
    t: ThemeSpec,
) -> (Rect, bool, bool) {
    let mut clicked = false;
    let mut open_settings = false;
    let row_outer_w = ui.available_width().max(160.0);
    let inset_x = 8.0_f32;
    let card_inner_w = (row_outer_w - inset_x * 2.0 - 20.0).max(100.0);
    let card_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 12 });
    let stops = ai_gradient_border_stops(t);

    let row_resp = ui.horizontal(|ui| {
        ui.add_space(inset_x);
        let card_slot = ui.painter().add(Shape::Noop);
        let frame_resp = Frame::new()
            .fill(Color32::TRANSPARENT)
            .corner_radius(card_cr)
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_min_width(card_inner_w);
                ui.set_max_width(card_inner_w);
                ui.horizontal(|ui| {
                    let (av_rect, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    paint_rounded_gradient(
                        ui.painter(),
                        av_rect,
                        CornerRadius::same(20),
                        &stops,
                        GradientAxis::Diagonal,
                        Some(Stroke::new(1.2_f32, Color32::WHITE)),
                    );
                    ui.painter().text(
                        av_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "AI",
                        FontId::proportional(14.5),
                        Color32::WHITE,
                    );

                    let text_col_w = ui.available_width().max(60.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(text_col_w, 40.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_max_width(text_col_w);
                            ui.allocate_ui_with_layout(
                                Vec2::new(text_col_w, 20.0),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    let (pill_txt, pill_col) = if !ai_card.addon_installed {
                                        ("Tùy chọn", t.warn_fg)
                                    } else if !ai_card.enabled {
                                        ("Đã tắt", t.text_muted)
                                    } else if ai_card.busy {
                                        ("Đang chạy", t.accent)
                                    } else {
                                        ("OpenAI", t.online_dot)
                                    };
                                    Frame::new()
                                        .fill(t.quote_bg)
                                        .corner_radius(CornerRadius::same(6))
                                        .inner_margin(Margin::symmetric(5, 1))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(pill_txt)
                                                    .size(9.5)
                                                    .strong()
                                                    .color(pill_col),
                                            );
                                        });
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("✨ Trợ lý AI")
                                                    .size(13.5)
                                                    .strong()
                                                    .color(t.text_primary),
                                            )
                                            .truncate(),
                                        );
                                    });
                                },
                            );
                            let sub = if ai_card.addon_installed {
                                format!("{} • Chat, Web, Ảnh, File", ai_card.model_label)
                            } else {
                                "Nhấn để cài hoặc cấu hình AI OpenAI".to_string()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(sub).size(11.5).color(t.text_muted),
                                )
                                .truncate(),
                            );
                        },
                    );
                });
            });
        (card_slot, frame_resp.response.interact(Sense::click()))
    });

    let (card_slot, resp) = row_resp.inner;
    let card_rect = resp.rect;
    let fill_col = if is_sel {
        t.sidebar_item_selected
    } else if resp.hovered() {
        t.sidebar_item_hover
    } else {
        t.card_bg
    };
    let mut shapes = Vec::with_capacity(4);
    if is_sel || resp.hovered() {
        if let Some(sh) = soft_shadow_shape(card_rect, card_cr, t.shadow_color, 10, [0, 3]) {
            shapes.push(sh);
        }
    }
    shapes.extend(rounded_gradient_shapes(
        card_rect,
        card_cr,
        &stops,
        GradientAxis::Diagonal,
        None,
    ));
    let inner_r = card_rect.shrink(2.2);
    let inner_cr = CornerRadius::same(card_cr.nw.saturating_sub(2));
    shapes.push(Shape::rect_filled(inner_r, inner_cr, fill_col));
    ui.painter().set(card_slot, Shape::Vec(shapes));

    if resp.clicked() {
        clicked = true;
    }
    resp.context_menu(|ui| {
        if ui.button("Mở Trợ lý AI").clicked() {
            clicked = true;
            ui.close_menu();
        }
        if ui.button("Cài đặt AI & Gói mở rộng...").clicked() {
            open_settings = true;
            ui.close_menu();
        }
    });
    (card_rect, clicked, open_settings)
}

#[allow(clippy::too_many_arguments)]
fn render_avatar_with_cache(
    ui: &mut egui::Ui,
    avatar_textures: &HashMap<String, TextureHandle>,
    avatar_url: &str,
    fallback_name: &str,
    is_group: bool,
    diameter: f32,
    ring_style: Option<(Color32, Color32, Color32)>,
) -> egui::Response {
    let clean_url = avatar_url.trim();
    if !clean_url.is_empty() {
        if let Some(tex) = avatar_textures.get(clean_url) {
            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
            ui.painter().image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            if let Some((ring_col, _, _)) = ring_style {
                ui.painter().circle_stroke(
                    rect.center(),
                    diameter * 0.5 - 1.0,
                    Stroke::new(2.0_f32, ring_col),
                );
            }
            return resp;
        }
    }

    let is_cloud = fallback_name == "Cloud của tôi";
    let default_col = if is_cloud {
        Color32::from_rgb(0, 132, 232)
    } else if is_group {
        Color32::from_rgb(56, 118, 206)
    } else {
        Color32::from_rgb(76, 122, 218)
    };
    let (fill_col, fg_col) = match ring_style {
        Some((_, fb_bg, fb_fg)) => (fb_bg, fb_fg),
        None => (default_col, Color32::WHITE),
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(diameter), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5 - 1.0, fill_col);
    if let Some((ring_col, _, _)) = ring_style {
        ui.painter().circle_stroke(
            rect.center(),
            diameter * 0.5 - 1.0,
            Stroke::new(2.0_f32, ring_col),
        );
    }
    let ch = fallback_name
        .chars()
        .find(|c| c.is_alphabetic())
        .or_else(|| fallback_name.chars().next())
        .unwrap_or('Z')
        .to_uppercase()
        .to_string();
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        ch,
        egui::FontId::proportional(diameter * 0.4),
        fg_col,
    );
    resp
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_conv_list_side_panel(
    ctx: &egui::Context,
    search_query: &mut String,
    conv_filter: &mut ConvFilter,
    conversations: &[Conversation],
    selected_conv_id: Option<&str>,
    avatar_textures: &HashMap<String, TextureHandle>,
    failed_images: &HashSet<String>,
    t: ThemeSpec,
) -> ConvListRenderOutput {
    render_conv_list_side_panel_ex(
        ctx,
        search_query,
        conv_filter,
        conversations,
        selected_conv_id,
        avatar_textures,
        failed_images,
        true,
        t,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_conv_list_side_panel_ex(
    ctx: &egui::Context,
    search_query: &mut String,
    conv_filter: &mut ConvFilter,
    conversations: &[Conversation],
    selected_conv_id: Option<&str>,
    avatar_textures: &HashMap<String, TextureHandle>,
    failed_images: &HashSet<String>,
    text_interactive: bool,
    t: ThemeSpec,
) -> ConvListRenderOutput {
    render_conv_list_side_panel_with_ai(
        ctx,
        search_query,
        conv_filter,
        conversations,
        selected_conv_id,
        avatar_textures,
        failed_images,
        &BTreeSet::new(),
        text_interactive,
        None,
        t,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_conv_list_side_panel_with_ai(
    ctx: &egui::Context,
    search_query: &mut String,
    conv_filter: &mut ConvFilter,
    conversations: &[Conversation],
    selected_conv_id: Option<&str>,
    avatar_textures: &HashMap<String, TextureHandle>,
    failed_images: &HashSet<String>,
    muted_conv_ids: &BTreeSet<String>,
    text_interactive: bool,
    ai_card: Option<&AiSidebarCardState>,
    t: ThemeSpec,
) -> ConvListRenderOutput {
    let mut to_fetch_avatars: Vec<String> = Vec::new();
    let mut clicked_conv: Option<String> = None;
    let mut open_global_search = false;
    let mut open_ai_settings = false;
    let mut toggle_pin: Option<(String, bool)> = None;
    let mut toggle_unread: Option<(String, bool)> = None;
    let mut toggle_mute: Option<String> = None;
    let mut open_info: Option<String> = None;

    let screen_w = ctx.screen_rect().width();
    let (min_w, def_w, max_w) = if screen_w < 880.0 {
        let max_conv = (screen_w - 64.0 - 280.0).clamp(200.0, 260.0);
        (190.0_f32, 230.0_f32.min(max_conv), max_conv)
    } else {
        let max_conv = (screen_w - 360.0).clamp(240.0, 420.0);
        (240.0_f32, 300.0_f32.min(max_conv), max_conv)
    };

    let panel_resp = egui::SidePanel::left("zalo-conv-list")
        .default_width(def_w)
        .width_range(min_w..=max_w)
        .resizable(true)
        .show_separator_line(false)
        .frame(Frame::new().fill(t.sidebar_bg).inner_margin(Margin::ZERO))
        .show(ctx, |ui| {
            let panel_rect = ui.max_rect();
            Frame::new()
                .fill(t.sidebar_bg)
                .inner_margin(Margin::symmetric(10, 10))
                .show(ui, |ui| {
                    let row_w = ui.available_width().max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(row_w, 28.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if paint_pill_button(
                                ui,
                                "Tìm chung",
                                false,
                                CornerRadius::same(12),
                                &t,
                            )
                            .on_hover_text("Tìm tất cả tin nhắn, file, link & tra SĐT (Ctrl+K)")
                            .clicked()
                            {
                                open_global_search = true;
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let pill_w = ui.available_width().max(80.0);
                                let pill_cr = CornerRadius::same(if t.widget_radius <= 4 {
                                    4
                                } else {
                                    14
                                });
                                Frame::new()
                                    .fill(t.input_bg)
                                    .stroke(Stroke::new(1.0_f32, t.border))
                                    .corner_radius(pill_cr)
                                    .inner_margin(Margin::symmetric(10, 4))
                                    .show(ui, |ui| {
                                        let edit_w = (pill_w - 22.0).max(56.0);
                                        ui.add(
                                            egui::TextEdit::singleline(search_query)
                                                .id(egui::Id::new("lvz_sidebar_search_input"))
                                                .frame(false)
                                                .hint_text("Tìm hội thoại...")
                                                .interactive(text_interactive)
                                                .desired_width(edit_w),
                                        );
                                    });
                            });
                        },
                    );
                    ui.add_space(8.0);
                    paint_segmented_tabs(
                        ui,
                        conv_filter,
                        &[
                            (ConvFilter::All, "Tất cả"),
                            (ConvFilter::Friends, "Bạn"),
                            (ConvFilter::Groups, "Nhóm"),
                            (ConvFilter::Unread, "Chưa đọc"),
                        ],
                        true,
                        &t,
                    );
                });
            let sep_y = ui.cursor().top();
            ui.painter().line_segment(
                [
                    Pos2::new(panel_rect.left(), sep_y),
                    Pos2::new(panel_rect.right(), sep_y),
                ],
                Stroke::new(1.0_f32, t.border),
            );
            ui.add_space(4.0);

            if let Some(ac) = ai_card.filter(|c| c.visible) {
                let (_, ai_clicked, ai_cfg_clicked) =
                    paint_ai_sidebar_card(ui, ac, selected_conv_id == Some(AI_CONV_ID), t);
                if ai_clicked {
                    clicked_conv = Some(AI_CONV_ID.to_string());
                }
                if ai_cfg_clicked {
                    open_ai_settings = true;
                }
                ui.add_space(6.0);
            }

            let q = search_query.trim().to_lowercase();
            let filtered: Vec<&Conversation> = conversations
                .iter()
                .filter(|c| match *conv_filter {
                    ConvFilter::All => true,
                    ConvFilter::Friends => !c.is_group,
                    ConvFilter::Groups => c.is_group,
                    ConvFilter::Unread => c.unread_count > 0,
                })
                .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q))
                .collect();

            ScrollArea::vertical()
                .id_salt("conv-scroll")
                .auto_shrink([false, false])
                .show_rows(ui, 66.0, filtered.len(), |ui, row_range| {
                    let row_outer_w = ui.available_width().max(160.0);
                    let inset_x = 8.0_f32;
                    let card_inner_w = (row_outer_w - inset_x * 2.0 - 20.0).max(100.0);
                    let card_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 12 });

                    for idx in row_range {
                        let c = filtered[idx];
                        let av_u = c.avatar_url.trim();
                        if !av_u.is_empty()
                            && !avatar_textures.contains_key(av_u)
                            && !failed_images.contains(av_u)
                        {
                            to_fetch_avatars.push(av_u.to_string());
                        }
                        let is_sel = selected_conv_id == Some(c.id.as_str());

                        let row_resp = ui.horizontal(|ui| {
                            ui.add_space(inset_x);
                            let card_slot = ui.painter().add(Shape::Noop);
                            let frame_resp = Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .corner_radius(card_cr)
                                .inner_margin(Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_min_width(card_inner_w);
                                    ui.set_max_width(card_inner_w);
                                    ui.horizontal(|ui| {
                                        render_avatar_with_cache(
                                            ui,
                                            avatar_textures,
                                            &c.avatar_url,
                                            &c.name,
                                            c.is_group,
                                            40.0,
                                            None,
                                        );
                                        let text_col_w = ui.available_width().max(60.0);
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(text_col_w, 40.0),
                                            Layout::top_down(Align::Min),
                                            |ui| {
                                                ui.set_max_width(text_col_w);
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(text_col_w, 20.0),
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        if c.last_ts > 0 {
                                                            ui.label(
                                                                RichText::new(format_ts(c.last_ts))
                                                                    .size(11.0)
                                                                    .color(t.text_muted),
                                                            );
                                                        }
                                                        ui.with_layout(
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                if muted_conv_ids.contains(&c.id) {
                                                                    Frame::new()
                                                                        .fill(t.quote_bg)
                                                                        .corner_radius(
                                                                            CornerRadius::same(6),
                                                                        )
                                                                        .inner_margin(
                                                                            Margin::symmetric(5, 1),
                                                                        )
                                                                        .show(ui, |ui| {
                                                                            ui.label(
                                                                                RichText::new(
                                                                                    "Tắt TB",
                                                                                )
                                                                                .size(9.5)
                                                                                .strong()
                                                                                .color(t.text_muted),
                                                                            );
                                                                        });
                                                                }
                                                                if c.is_pinned {
                                                                    Frame::new()
                                                                        .fill(t.quote_bg)
                                                                        .corner_radius(
                                                                            CornerRadius::same(6),
                                                                        )
                                                                        .inner_margin(
                                                                            Margin::symmetric(5, 1),
                                                                        )
                                                                        .show(ui, |ui| {
                                                                            ui.label(
                                                                                RichText::new(
                                                                                    "Ghim",
                                                                                )
                                                                                .size(9.5)
                                                                                .strong()
                                                                                .color(t.accent),
                                                                            );
                                                                        });
                                                                }
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(&c.name)
                                                                            .size(13.5)
                                                                            .strong()
                                                                            .color(t.text_primary),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(text_col_w, 18.0),
                                                    Layout::right_to_left(Align::Center),
                                                    |ui| {
                                                        if c.unread_count > 0 {
                                                            let badge_slot =
                                                                ui.painter().add(Shape::Noop);
                                                            let badge_cr = CornerRadius::same(10);
                                                            let badge_resp = Frame::new()
                                                                .fill(Color32::TRANSPARENT)
                                                                .corner_radius(badge_cr)
                                                                .inner_margin(Margin::symmetric(
                                                                    6, 1,
                                                                ))
                                                                .show(ui, |ui| {
                                                                    ui.label(
                                                                        RichText::new(
                                                                            c.unread_count
                                                                                .to_string(),
                                                                        )
                                                                        .size(10.5)
                                                                        .strong()
                                                                        .color(t.badge_fg),
                                                                    );
                                                                });
                                                            paint_elevated_card_bg(
                                                                ui.painter(),
                                                                badge_slot,
                                                                badge_resp.response.rect,
                                                                badge_cr,
                                                                t.badge_bg,
                                                                Stroke::NONE,
                                                                None,
                                                            );
                                                        }
                                                        ui.with_layout(
                                                            Layout::left_to_right(Align::Center),
                                                            |ui| {
                                                                let preview =
                                                                    if c.last_message.is_empty() {
                                                                        if c.is_group {
                                                                            "Nhóm chat".to_string()
                                                                        } else {
                                                                            "Bạn bè".to_string()
                                                                        }
                                                                    } else if c
                                                                        .last_message
                                                                        .contains("\n──\n")
                                                                        || c.last_message
                                                                            .trim_start()
                                                                            .starts_with(
                                                                                "[Liên kết]",
                                                                            )
                                                                    {
                                                                        format_link_sidebar_preview(
                                                                            &c.last_message,
                                                                            "",
                                                                        )
                                                                    } else {
                                                                        c.last_message.clone()
                                                                    };
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(preview)
                                                                            .size(12.0)
                                                                            .color(t.text_muted),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            },
                                                        );
                                                    },
                                                );
                                            },
                                        );
                                    });
                                });
                            (card_slot, frame_resp.response.interact(Sense::click()))
                        });

                        let (card_slot, resp) = row_resp.inner;
                        let card_rect = resp.rect;
                        let hovered = resp.hovered();

                        if is_sel {
                            let sel_border = Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(
                                    t.accent.r(),
                                    t.accent.g(),
                                    t.accent.b(),
                                    95,
                                ),
                            );
                            if t.has_gradients {
                                paint_gradient_card_bg(
                                    ui.painter(),
                                    card_slot,
                                    card_rect,
                                    card_cr,
                                    &t.sidebar_sel_stops(),
                                    GradientAxis::Horizontal,
                                    Some(sel_border),
                                    Some((t.shadow_color, 8, [0, 2])),
                                );
                            } else {
                                paint_elevated_card_bg(
                                    ui.painter(),
                                    card_slot,
                                    card_rect,
                                    card_cr,
                                    t.sidebar_item_selected,
                                    sel_border,
                                    None,
                                );
                            }
                            let bar = Rect::from_min_size(
                                Pos2::new(card_rect.left() + 4.0, card_rect.top() + 10.0),
                                Vec2::new(3.0, (card_rect.height() - 20.0).max(10.0)),
                            );
                            if t.has_prism_accents {
                                paint_prism_hairline(ui.painter(), bar);
                            } else {
                                ui.painter().rect_filled(
                                    bar,
                                    CornerRadius::same(2),
                                    t.sidebar_selected_bar,
                                );
                            }
                        } else if hovered {
                            paint_elevated_card_bg(
                                ui.painter(),
                                card_slot,
                                card_rect,
                                card_cr,
                                t.sidebar_item_hover,
                                Stroke::new(1.0_f32, t.border),
                                None,
                            );
                        }

                        if resp.clicked() {
                            clicked_conv = Some(c.id.clone());
                        }
                        resp.context_menu(|ui| {
                            if ui
                                .button(if c.is_pinned {
                                    "Bỏ ghim hội thoại"
                                } else {
                                    "Ghim hội thoại"
                                })
                                .clicked()
                            {
                                toggle_pin = Some((c.id.clone(), !c.is_pinned));
                                ui.close_menu();
                            }
                            if ui
                                .button(if c.unread_count > 0 {
                                    "Đánh dấu đã đọc"
                                } else {
                                    "Đánh dấu chưa đọc"
                                })
                                .clicked()
                            {
                                toggle_unread = Some((c.id.clone(), c.unread_count == 0));
                                ui.close_menu();
                            }
                            if ui
                                .button(if muted_conv_ids.contains(&c.id) {
                                    "Bật thông báo hội thoại"
                                } else {
                                    "Tắt thông báo hội thoại"
                                })
                                .clicked()
                            {
                                toggle_mute = Some(c.id.clone());
                                ui.close_menu();
                            }
                            if ui.button("Kho ảnh, file & thông tin").clicked() {
                                open_info = Some(c.id.clone());
                                ui.close_menu();
                            }
                        });
                        ui.add_space(4.0);
                    }
                });

            ui.painter().line_segment(
                [
                    Pos2::new(panel_rect.right() - 0.5, panel_rect.top()),
                    Pos2::new(panel_rect.right() - 0.5, panel_rect.bottom()),
                ],
                Stroke::new(1.0_f32, t.border),
            );
        });

    ConvListRenderOutput {
        panel_rect: panel_resp.response.rect,
        to_fetch_avatars,
        clicked_conv,
        open_global_search,
        open_ai_settings,
        toggle_pin,
        toggle_unread,
        toggle_mute,
        open_info,
    }
}

fn paint_popup_menu_item(ui: &mut egui::Ui, label: &str, t: &ThemeSpec) -> egui::Response {
    let w = ui.available_width().max(180.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(12.5), t.text_primary);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 28.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(8),
            t.sidebar_item_hover,
        );
    }
    ui.painter().galley(
        Pos2::new(rect.left() + 10.0, rect.center().y - galley.size().y * 0.5),
        galley,
        if resp.hovered() {
            t.accent
        } else {
            t.text_primary
        },
    );
    resp
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_chat_header_bar(
    ui: &mut egui::Ui,
    selected: Option<&Conversation>,
    avatar_textures: &HashMap<String, TextureHandle>,
    ram_private_mb: f64,
    ws_status: &WsStatus,
    sync_status: &str,
    search_open: bool,
    info_open: bool,
    call_state: CallHeaderState,
    t: ThemeSpec,
) -> ChatHeaderActions {
    render_chat_header_bar_ex(
        ui,
        selected,
        avatar_textures,
        ram_private_mb,
        ws_status,
        sync_status,
        search_open,
        info_open,
        call_state,
        None,
        false,
        t,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_chat_header_bar_ex(
    ui: &mut egui::Ui,
    selected: Option<&Conversation>,
    avatar_textures: &HashMap<String, TextureHandle>,
    ram_private_mb: f64,
    ws_status: &WsStatus,
    sync_status: &str,
    search_open: bool,
    info_open: bool,
    call_state: CallHeaderState,
    ai_state: Option<AiHeaderState>,
    pin_enabled: bool,
    t: ThemeSpec,
) -> ChatHeaderActions {
    let mut actions = ChatHeaderActions {
        mobile_sync: false,
        full_resync: false,
        refresh: false,
        test_notify: false,
        toggle_search: false,
        toggle_info: false,
        start_audio_call: false,
        start_video_call: false,
        open_ai_workspace: false,
        open_ai_settings: false,
        ai_summarize_conv: false,
        ai_translate_conv_vi: false,
        ai_translate_conv_en: false,
        open_pin_settings: false,
        lock_now: false,
        left_rect: Rect::NOTHING,
        right_rect: Rect::NOTHING,
        sync_btn_rect: Rect::NOTHING,
    };

    let compact_pad = if ui.available_width() < 360.0 { 10 } else { 16 };
    let header_frame = Frame::new()
        .fill(t.surface_glass)
        .inner_margin(Margin::symmetric(compact_pad, 10))
        .show(ui, |ui| {
            let header_w = ui.available_width().max(120.0);
            ui.allocate_ui_with_layout(
                Vec2::new(header_w, 42.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = if header_w < 360.0 { 4.0 } else { 6.0 };
                    let mut track_right = |rect: Rect| {
                        actions.right_rect = if actions.right_rect == Rect::NOTHING {
                            rect
                        } else {
                            actions.right_rect.union(rect)
                        };
                    };

                    let (dot_col, short_status, full_status) = match ws_status {
                        WsStatus::Connected => (
                            t.online_dot,
                            "Realtime".to_string(),
                            "Realtime đang hoạt động".to_string(),
                        ),
                        WsStatus::Connecting => (
                            t.warn_fg,
                            "Đang kết nối...".to_string(),
                            "Đang kết nối WS...".to_string(),
                        ),
                        WsStatus::Disconnected => (
                            t.text_muted,
                            "Chưa kết nối".to_string(),
                            "Chưa kết nối WS".to_string(),
                        ),
                        WsStatus::Error(e) => (t.error_fg, "Mất kết nối".to_string(), e.clone()),
                    };
                    let status_tip = if sync_status.is_empty() {
                        format!("{short_status}: {full_status}\nRAM Private: {ram_private_mb:.1} MB")
                    } else {
                        format!(
                            "{short_status}: {full_status}\n{sync_status}\nRAM Private: {ram_private_mb:.1} MB"
                        )
                    };

                    // 1. Compact Status + RAM Pill (hidden below 305px so title keeps readable width; tooltip stays on Đồng bộ)
                    if header_w >= 305.0 {
                        let ram_text = if header_w >= 520.0 {
                            format!("RAM {ram_private_mb:.1} MB")
                        } else if header_w >= 380.0 {
                            format!("{ram_private_mb:.1} MB")
                        } else {
                            format!("{ram_private_mb:.0}M")
                        };
                        let ram_pill_bg = Color32::from_rgba_unmultiplied(
                            t.online_dot.r(),
                            t.online_dot.g(),
                            t.online_dot.b(),
                            22,
                        );
                        let ram_pill_border = Color32::from_rgba_unmultiplied(
                            t.online_dot.r(),
                            t.online_dot.g(),
                            t.online_dot.b(),
                            70,
                        );
                        let ram_resp = Frame::new()
                            .fill(ram_pill_bg)
                            .stroke(Stroke::new(1.0_f32, ram_pill_border))
                            .corner_radius(CornerRadius::same(12))
                            .inner_margin(Margin::symmetric(9, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
                                    ui.painter().circle_filled(dot_r.center(), 3.5, dot_col);
                                    ui.label(
                                        RichText::new(ram_text)
                                            .size(11.5)
                                            .strong()
                                            .color(t.online_dot),
                                    );
                                });
                            });
                        track_right(ram_resp.response.rect);
                        ram_resp.response.on_hover_text(status_tip.clone());
                    }

                    // 2. Đồng bộ ▾ Dropdown Pill
                    let sync_popup_id = ui.make_persistent_id("lvz-header-sync-menu");
                    let sync_open = ui.memory(|m| m.is_popup_open(sync_popup_id));
                    let sync_label = if header_w < 260.0 {
                        "Đ.bộ"
                    } else if header_w < 360.0 {
                        "Đ.bộ ▾"
                    } else {
                        "Đồng bộ ▾"
                    };
                    let sync_tip = if header_w < 305.0 {
                        format!("Đồng bộ ĐT, đồng bộ sâu, làm mới & test thông báo\n{status_tip}")
                    } else {
                        "Đồng bộ ĐT, đồng bộ sâu, làm mới & test thông báo".to_string()
                    };
                    let sync_btn = paint_pill_button(
                        ui,
                        sync_label,
                        sync_open,
                        CornerRadius::same(12),
                        &t,
                    )
                    .on_hover_text(sync_tip);
                    actions.sync_btn_rect = sync_btn.rect;
                    track_right(sync_btn.rect);
                    if sync_btn.clicked() {
                        ui.memory_mut(|m| m.toggle_popup(sync_popup_id));
                    }
                    egui::popup::popup_below_widget(
                        ui,
                        sync_popup_id,
                        &sync_btn,
                        egui::PopupCloseBehavior::CloseOnClickOutside,
                        |ui| {
                            ui.set_min_width(204.0);
                            if paint_popup_menu_item(ui, "Đồng bộ ĐT", &t)
                                .on_hover_text("Kéo toàn bộ lịch sử tin nhắn 1-1 & nhóm từ Zalo trên điện thoại sang LVZ")
                                .clicked()
                            {
                                actions.mobile_sync = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if paint_popup_menu_item(ui, "Đồng bộ sâu", &t)
                                .on_hover_text("Đồng bộ sâu toàn bộ tin nhắn offline, trạng thái đã đọc, thành viên nhóm & file/ảnh nhóm từ máy chủ Zalo")
                                .clicked()
                            {
                                actions.full_resync = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if paint_popup_menu_item(ui, "Làm mới", &t)
                                .on_hover_text("Đồng bộ hồ sơ, Cloud, ghim & tin nhắn gần đây")
                                .clicked()
                            {
                                actions.refresh = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            ui.separator();
                            if paint_popup_menu_item(ui, "Test TB", &t)
                                .on_hover_text("Kiểm tra thông báo Windows + âm báo")
                                .clicked()
                            {
                                actions.test_notify = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            ui.separator();
                            if pin_enabled
                                && paint_popup_menu_item(ui, "🔒 Khóa ngay (Ctrl+L)", &t)
                                    .on_hover_text("Khóa ứng dụng ngay bằng mã PIN 5 số")
                                    .clicked()
                            {
                                actions.lock_now = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                            if paint_popup_menu_item(ui, "Cài đặt / Khóa PIN 5 số...", &t)
                                .on_hover_text("Bật, đổi, tắt mã PIN 5 số & cấu hình tự động khóa")
                                .clicked()
                            {
                                actions.open_pin_settings = true;
                                ui.memory_mut(|m| m.close_popup());
                            }
                        },
                    );

                    // 2.25 Compact PIN Lock / Settings Pill (only when header_w >= 360.0; narrow widths use Đồng bộ ▾)
                    if header_w >= 360.0 {
                        if pin_enabled {
                            if header_w >= 540.0 {
                                let pin_btn = paint_pill_button(
                                    ui,
                                    "🔑 PIN",
                                    false,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Cài đặt / đổi / tắt mã PIN 5 số");
                                track_right(pin_btn.rect);
                                if pin_btn.clicked() {
                                    actions.open_pin_settings = true;
                                }
                            }
                            let lock_btn = paint_pill_button(
                                ui,
                                "🔒",
                                true,
                                CornerRadius::same(12),
                                &t,
                            )
                            .on_hover_text(if header_w >= 540.0 {
                                "Khóa ứng dụng ngay (Ctrl+L)"
                            } else {
                                "Khóa ứng dụng ngay (Ctrl+L) — cài đặt PIN trong Đồng bộ ▾"
                            });
                            track_right(lock_btn.rect);
                            if lock_btn.clicked() {
                                actions.lock_now = true;
                            }
                        } else {
                            let pin_lbl = if header_w >= 520.0 { "🔑 PIN" } else { "🔑" };
                            let pin_btn = paint_pill_button(
                                ui,
                                pin_lbl,
                                false,
                                CornerRadius::same(12),
                                &t,
                            )
                            .on_hover_text("Bật & cài đặt khóa mã PIN 5 số");
                            track_right(pin_btn.rect);
                            if pin_btn.clicked() {
                                actions.open_pin_settings = true;
                            }
                        }
                    }

                    // 2.5 Optional AI Dropdown / Settings Pill
                    if let Some(ai_st) = ai_state.filter(|s| s.show_header_ai_btn) {
                        if ai_st.is_ai_conv {
                            if header_w >= 260.0 {
                                let cfg_lbl = if header_w < 360.0 { "Cài đặt AI" } else { "⚙ Cài đặt AI" };
                                let cfg_btn = paint_pill_button(
                                    ui,
                                    cfg_lbl,
                                    false,
                                    CornerRadius::same(12),
                                    &t,
                                )
                                .on_hover_text("Cài đặt gói mở rộng LVZ-AI.exe & OpenAI API key");
                                track_right(cfg_btn.rect);
                                if cfg_btn.clicked() {
                                    actions.open_ai_settings = true;
                                }
                            }
                        } else if header_w >= 310.0 {
                            let ai_popup_id = ui.make_persistent_id("lvz-header-ai-menu");
                            let ai_open = ui.memory(|m| m.is_popup_open(ai_popup_id));
                            let ai_label = if header_w < 380.0 { "AI" } else { "✨ AI ▾" };
                            let ai_btn = paint_pill_button(
                                ui,
                                ai_label,
                                ai_open || ai_st.addon_installed,
                                CornerRadius::same(12),
                                &t,
                            )
                            .on_hover_text("Trợ lý AI OpenAI: tóm tắt/dịch hội thoại, tạo ảnh, tìm web, xử lý file");
                            track_right(ai_btn.rect);
                            if ai_btn.clicked() {
                                ui.memory_mut(|m| m.toggle_popup(ai_popup_id));
                            }
                            egui::popup::popup_below_widget(
                                ui,
                                ai_popup_id,
                                &ai_btn,
                                egui::PopupCloseBehavior::CloseOnClickOutside,
                                |ui| {
                                    ui.set_min_width(228.0);
                                    if paint_popup_menu_item(ui, "Mở Trợ lý AI (Khung riêng)", &t)
                                        .clicked()
                                    {
                                        actions.open_ai_workspace = true;
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                    if selected.is_some() {
                                        ui.separator();
                                        if paint_popup_menu_item(ui, "Tóm tắt đoạn chat này", &t)
                                            .clicked()
                                        {
                                            actions.ai_summarize_conv = true;
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                        if paint_popup_menu_item(ui, "Dịch đoạn chat → Tiếng Việt", &t)
                                            .clicked()
                                        {
                                            actions.ai_translate_conv_vi = true;
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                        if paint_popup_menu_item(ui, "Dịch đoạn chat → English", &t)
                                            .clicked()
                                        {
                                            actions.ai_translate_conv_en = true;
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                    }
                                    ui.separator();
                                    let cfg_item_lbl = if ai_st.addon_installed {
                                        if ai_st.enabled {
                                            "Cài đặt AI & Models..."
                                        } else {
                                            "Bật & Cấu hình AI..."
                                        }
                                    } else {
                                        "Tải & Cài đặt Gói AI (tùy chọn)..."
                                    };
                                    if paint_popup_menu_item(ui, cfg_item_lbl, &t).clicked() {
                                        actions.open_ai_settings = true;
                                        ui.memory_mut(|m| m.close_popup());
                                    }
                                },
                            );
                        }
                    }

                    // 3 & 4. Thông tin & Tìm pills
                    if selected.is_some() {
                        let info_label = if header_w < 380.0 {
                            "TT"
                        } else if info_open {
                            "Đóng TT"
                        } else {
                            "Thông tin"
                        };
                        let info_btn = paint_pill_button(
                            ui,
                            info_label,
                            info_open,
                            CornerRadius::same(12),
                            &t,
                        )
                        .on_hover_text("Kho ảnh, file, link, vị trí & thành viên (Ctrl+I)");
                        track_right(info_btn.rect);
                        if info_btn.clicked() {
                            actions.toggle_info = true;
                        }

                        let find_label = if header_w < 360.0 {
                            "Tìm"
                        } else if search_open {
                            if header_w < 380.0 {
                                "× Tìm"
                            } else {
                                "Đóng tìm"
                            }
                        } else {
                            "Tìm"
                        };
                        let find_btn = paint_pill_button(
                            ui,
                            find_label,
                            search_open,
                            CornerRadius::same(12),
                            &t,
                        )
                        .on_hover_text("Tìm tin nhắn trong hội thoại này (Ctrl+F)");
                        track_right(find_btn.rect);
                        if find_btn.clicked() {
                            actions.toggle_search = true;
                        }

                        if call_state.can_call {
                            let call_enabled = call_state.available && !call_state.in_call;
                            let disabled_tip = if !call_state.available {
                                "Chưa tìm thấy ZaloCall.exe — cài đặt Zalo PC để sử dụng nghe gọi"
                            } else if call_state.in_call {
                                "Đang trong cuộc gọi khác"
                            } else {
                                ""
                            };
                            let audio_tip = if call_enabled {
                                if call_state.is_group {
                                    "Gọi thoại nhóm"
                                } else {
                                    "Gọi thoại"
                                }
                            } else {
                                disabled_tip
                            };
                            let video_tip = if call_enabled {
                                if call_state.is_group {
                                    "Gọi video nhóm"
                                } else {
                                    "Gọi video"
                                }
                            } else {
                                disabled_tip
                            };
                            if header_w >= 540.0 {
                                let video_btn = ui
                                    .add_enabled_ui(call_enabled, |ui| {
                                        paint_pill_button(
                                            ui,
                                            "Video",
                                            false,
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                    })
                                    .inner
                                    .on_hover_text(video_tip)
                                    .on_disabled_hover_text(video_tip);
                                track_right(video_btn.rect);
                                if call_enabled && video_btn.clicked() {
                                    actions.start_video_call = true;
                                }

                                let audio_btn = ui
                                    .add_enabled_ui(call_enabled, |ui| {
                                        paint_pill_button(
                                            ui,
                                            "Gọi",
                                            false,
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                    })
                                    .inner
                                    .on_hover_text(audio_tip)
                                    .on_disabled_hover_text(audio_tip);
                                track_right(audio_btn.rect);
                                if call_enabled && audio_btn.clicked() {
                                    actions.start_audio_call = true;
                                }
                            } else {
                                let call_popup_id = ui.make_persistent_id("lvz-header-call-menu");
                                let call_open = ui.memory(|m| m.is_popup_open(call_popup_id));
                                let menu_tip = if call_enabled {
                                    "Gọi thoại hoặc gọi video"
                                } else {
                                    disabled_tip
                                };
                                let call_label = if header_w < 360.0 { "Gọi" } else { "Gọi ▾" };
                                let call_btn = ui
                                    .add_enabled_ui(call_enabled, |ui| {
                                        paint_pill_button(
                                            ui,
                                            call_label,
                                            call_open,
                                            CornerRadius::same(12),
                                            &t,
                                        )
                                    })
                                    .inner
                                    .on_hover_text(menu_tip)
                                    .on_disabled_hover_text(menu_tip);
                                track_right(call_btn.rect);
                                if call_enabled && call_btn.clicked() {
                                    ui.memory_mut(|m| m.toggle_popup(call_popup_id));
                                }
                                egui::popup::popup_below_widget(
                                    ui,
                                    call_popup_id,
                                    &call_btn,
                                    egui::PopupCloseBehavior::CloseOnClickOutside,
                                    |ui| {
                                        ui.set_min_width(148.0);
                                        if paint_popup_menu_item(ui, "Gọi thoại", &t).clicked() {
                                            actions.start_audio_call = true;
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                        if paint_popup_menu_item(ui, "Gọi video", &t).clicked() {
                                            actions.start_video_call = true;
                                            ui.memory_mut(|m| m.close_popup());
                                        }
                                    },
                                );
                            }
                        }
                    }

                    // Left Title & Avatar clamped strictly within remaining width
                    let left_avail_w = ui.available_width().max(0.0);
                    if left_avail_w >= 12.0 {
                        let left_resp = ui.allocate_ui_with_layout(
                            Vec2::new(left_avail_w, 38.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_max_width(left_avail_w);
                                if ai_state.is_some_and(|s| s.is_ai_conv) {
                                    if left_avail_w >= 88.0 {
                                        let (av_rect, _) =
                                            ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
                                        paint_rounded_gradient(
                                            ui.painter(),
                                            av_rect,
                                            CornerRadius::same(18),
                                            &ai_gradient_border_stops(t),
                                            GradientAxis::Diagonal,
                                            Some(Stroke::new(1.0_f32, Color32::WHITE)),
                                        );
                                        ui.painter().text(
                                            av_rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "AI",
                                            FontId::proportional(13.5),
                                            Color32::WHITE,
                                        );
                                    }
                                    let title_w = ui.available_width().max(8.0);
                                    ui.vertical(|ui| {
                                        ui.set_max_width(title_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("✨ Trợ lý AI • OpenAI")
                                                    .size(15.5)
                                                    .strong()
                                                    .color(t.text_primary),
                                            )
                                            .truncate(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("Chat, Tìm web, Tạo ảnh, Đọc/Dịch & Xuất file")
                                                    .size(11.5)
                                                    .color(t.text_muted),
                                            )
                                            .truncate(),
                                        );
                                    });
                                } else if let Some(conv) = selected {
                                    if left_avail_w >= 88.0 {
                                        render_avatar_with_cache(
                                            ui,
                                            avatar_textures,
                                            &conv.avatar_url,
                                            &conv.name,
                                            conv.is_group,
                                            36.0,
                                            None,
                                        );
                                    }
                                    let title_w = ui.available_width().max(8.0);
                                    ui.vertical(|ui| {
                                        ui.set_max_width(title_w);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&conv.name)
                                                    .size(15.5)
                                                    .strong()
                                                    .color(t.text_primary),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&conv.name);
                                        let sub = if conv.is_group {
                                            format!("Nhóm • ID {}", conv.peer_id)
                                        } else {
                                            format!("Trò chuyện 1-1 • UID {}", conv.peer_id)
                                        };
                                        let show_sync_chip = !sync_status.is_empty()
                                            && sync_status != "Realtime + Đã đồng bộ"
                                            && header_w >= 460.0
                                            && title_w >= 180.0;
                                        if show_sync_chip {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&sub)
                                                            .size(11.5)
                                                            .color(t.text_muted),
                                                    )
                                                    .truncate(),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!("• {sync_status}"))
                                                            .size(11.0)
                                                            .color(t.accent),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(sync_status);
                                            });
                                        } else {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&sub)
                                                        .size(11.5)
                                                        .color(t.text_muted),
                                                )
                                                .truncate(),
                                            );
                                        }
                                    });
                                } else {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new("Chọn một hội thoại để bắt đầu")
                                                .size(15.0)
                                                .strong()
                                                .color(t.text_primary),
                                        )
                                        .truncate(),
                                    );
                                }
                            },
                        );
                        actions.left_rect = left_resp.response.rect;
                    } else {
                        actions.left_rect = Rect::from_min_size(ui.cursor().min, Vec2::ZERO);
                    }
                },
            );
        });

    let hr = header_frame.response.rect;
    if t.has_prism_accents {
        let line = Rect::from_min_max(Pos2::new(hr.left(), hr.bottom() - 2.0), hr.max);
        paint_prism_hairline(ui.painter(), line);
    } else {
        ui.painter().line_segment(
            [
                Pos2::new(hr.left(), hr.bottom() - 0.5),
                Pos2::new(hr.right(), hr.bottom() - 0.5),
            ],
            Stroke::new(1.0_f32, t.border),
        );
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_conversations() -> Vec<Conversation> {
        let mut list = Vec::new();
        for i in 0..80 {
            let unread = if i == 3 { 19 } else { 0 };
            let name = match i {
                0 => "Nhóm dự án Alpha".to_string(),
                1 => "NHÓM THẢO LUẬN KỸ THUẬT VỚI TIÊU ĐỀ CỰC DÀI ĐỂ TEST CẮT CHỮ".to_string(),
                3 => "Hệ thống".to_string(),
                _ => format!("Hội thoại thử nghiệm số {i} tên dài bất thường"),
            };
            let msg = match i {
                0 => "[Liên kết] https://github.com/example/very-long-url-path-overflow-check".to_string(),
                3 => "Đăng nhập Zalo trên máy tính thành công trên thiết bị Windows x64".to_string(),
                _ => "Nội dung tin nhắn mẫu rất dài để kiểm tra tràn lề ngang trong sidebar".to_string(),
            };
            list.push(Conversation {
                id: format!("g100000000{i}"),
                peer_id: format!("100000000{i}"),
                name,
                is_group: i % 2 == 0,
                is_pinned: i == 0,
                last_message: msg,
                last_ts: 1796459000000 - (i as i64) * 60_000,
                unread_count: unread,
                avatar_url: String::new(),
            });
        }
        list
    }

    #[test]
    fn sidebar_and_header_have_zero_black_gap_and_zero_overlap() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let convs = sample_conversations();
        let long_selected = Conversation {
            id: "g9000000000000000001".to_string(),
            peer_id: "9000000000000000001".to_string(),
            name: "Nhóm dự án Alpha — nhóm chat có tên rất dài để kiểm tra không đè chữ header".to_string(),
            is_group: true,
            is_pinned: false,
            last_message: String::new(),
            last_ts: 1796459000000,
            unread_count: 0,
            avatar_url: String::new(),
        };
        let avatar_textures = HashMap::new();
        let failed_images = HashSet::new();
        let t = ThemePreset::ObsidianPrism.spec();
        let mut search = String::new();
        let mut filter = ConvFilter::All;

        let mut nav_rect = Rect::NOTHING;
        let mut conv_rect = Rect::NOTHING;
        let mut central_rect = Rect::NOTHING;
        let mut header_left = Rect::NOTHING;
        let mut header_right = Rect::NOTHING;

        for _frame in 0..3 {
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 700.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                nav_rect = egui::SidePanel::left("zalo-nav-rail")
                    .exact_width(64.0)
                    .resizable(false)
                    .frame(Frame::new().fill(t.rail_bg).inner_margin(Margin::symmetric(8, 12)))
                    .show(ctx, |ui| {
                        ui.label("LVZ");
                    })
                    .response
                    .rect;

                let out = render_conv_list_side_panel(
                    ctx,
                    &mut search,
                    &mut filter,
                    &convs,
                    Some(&convs[0].id),
                    &avatar_textures,
                    &failed_images,
                    t,
                );
                conv_rect = out.panel_rect;

                let cp_resp = egui::CentralPanel::default()
                    .frame(Frame::new().fill(t.chat_bg))
                    .show(ctx, |ui| {
                        let actions = render_chat_header_bar(
                            ui,
                            Some(&long_selected),
                            &avatar_textures,
                            68.5,
                            &WsStatus::Connected,
                            "Realtime + Đã đồng bộ",
                            false,
                            false,
                            CallHeaderState::default(),
                            t,
                        );
                        header_left = actions.left_rect;
                        header_right = actions.right_rect;
                    });
                central_rect = cp_resp.response.rect;
            });
        }

        assert!(
            (conv_rect.min.x - nav_rect.max.x).abs() <= 1.0,
            "unexpected gap between nav_rail ({nav_rect:?}) and conv_list ({conv_rect:?})"
        );
        assert!(
            (central_rect.min.x - conv_rect.max.x).abs() <= 1.0,
            "black gap detected between conv_list ({conv_rect:?}) and central_panel ({central_rect:?})"
        );
        assert!(
            conv_rect.width() <= 301.0,
            "conv_list expanded wider than default 300px: {conv_rect:?}"
        );
        assert!(
            header_left.max.x <= header_right.min.x + 1.0,
            "header title ({header_left:?}) overlapped right controls ({header_right:?})"
        );
    }

    #[test]
    fn conv_list_never_queues_failed_avatar_url() {
        let ctx = egui::Context::default();
        let mut convs = sample_conversations();
        convs.truncate(1);
        convs[0].avatar_url = "https://example.invalid/dead_avatar.jpg".to_string();
        let avatar_textures = HashMap::new();
        let mut failed_images = HashSet::new();
        failed_images.insert(convs[0].avatar_url.clone());
        let t = ThemePreset::ObsidianPrism.spec();
        let mut search = String::new();
        let mut filter = ConvFilter::All;
        let mut queued = Vec::new();
        let raw_input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw_input, |ctx| {
            let out = render_conv_list_side_panel(
                ctx,
                &mut search,
                &mut filter,
                &convs,
                None,
                &avatar_textures,
                &failed_images,
                t,
            );
            queued = out.to_fetch_avatars;
        });
        assert!(queued.is_empty(), "failed avatar should not be re-queued: {queued:?}");
    }

    #[test]
    fn unread_filter_and_info_header_keep_layout_clean_at_960px() {
        let ctx = egui::Context::default();
        let mut convs = sample_conversations();
        convs[0].unread_count = 0;
        convs[1].unread_count = 3;
        let avatar_textures = HashMap::new();
        let failed_images = HashSet::new();
        let t = ThemePreset::ObsidianPrism.spec();
        let mut search = String::new();
        let mut filter = ConvFilter::Unread;
        let mut conv_rect = Rect::NOTHING;
        let mut header_left = Rect::NOTHING;
        let mut header_right = Rect::NOTHING;

        for _ in 0..2 {
            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 700.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                let _ = egui::SidePanel::left("zalo-nav-rail")
                    .exact_width(64.0)
                    .resizable(false)
                    .show(ctx, |ui| ui.label("LVZ"));
                let out = render_conv_list_side_panel(
                    ctx,
                    &mut search,
                    &mut filter,
                    &convs,
                    Some(&convs[1].id),
                    &avatar_textures,
                    &failed_images,
                    t,
                );
                conv_rect = out.panel_rect;
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let actions = render_chat_header_bar(
                        ui,
                        Some(&convs[1]),
                        &avatar_textures,
                        68.5,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        true,
                        CallHeaderState::default(),
                        t,
                    );
                    header_left = actions.left_rect;
                    header_right = actions.right_rect;
                });
            });
        }

        assert!(
            conv_rect.width() <= 301.0,
            "unread pill expanded sidebar past 300px: {conv_rect:?}"
        );
        assert!(
            header_left.max.x <= header_right.min.x + 1.0,
            "info-open header left ({header_left:?}) overlapped right ({header_right:?})"
        );
    }

    #[test]
    fn classify_mobile_sync_banner_distinguishes_error_warn_and_success() {
        assert_eq!(
            classify_mobile_sync_banner(true, "Tải bản sao lưu lỗi HTTP 404 Not Found"),
            MobileSyncBannerKind::Active
        );
        assert_eq!(
            classify_mobile_sync_banner(false, "Tải bản sao lưu lỗi HTTP 404 Not Found"),
            MobileSyncBannerKind::Error
        );
        assert_eq!(
            classify_mobile_sync_banner(false, "Giải nén CrossDB thất bại: bad padding"),
            MobileSyncBannerKind::Error
        );
        assert_eq!(
            classify_mobile_sync_banner(false, "Đã hủy đồng bộ từ điện thoại."),
            MobileSyncBannerKind::Warning
        );
        assert_eq!(
            classify_mobile_sync_banner(false, "Đã đồng bộ thành công 120 tin nhắn từ điện thoại (5 hội thoại)!"),
            MobileSyncBannerKind::Success
        );
    }

    #[test]
    fn parse_link_card_view_cleans_legacy_and_structured_links() {
        let legacy = ChatMessage {
            msg_id: "1".to_string(),
            cli_msg_id: "1".to_string(),
            conv_id: "g1".to_string(),
            sender_id: "2".to_string(),
            sender_name: "Peer".to_string(),
            content: "[Liên kết] @All\nhttps://x.com/user/status/99\nhttps://x.com/user/status/99\n\n\nPost body line 1\n\n\nPost body line 2".to_string(),
            thumb_url: String::new(),
            file_url: "https://x.com/user/status/99".to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 100,
            is_self: false,
            msg_type: "chat.recommended".to_string(),
        };
        let card = parse_link_card_view(&legacy).expect("legacy link parses");
        assert_eq!(card.domain, "x.com");
        assert_eq!(card.caption, "@All");
        assert_eq!(card.title, "Post body line 1");
        assert_eq!(card.desc, "Post body line 2");
        assert!(!card.title.contains("[Liên kết]"));
        assert!(!card.desc.contains("https://x.com/user/status/99"));

        let structured = ChatMessage {
            msg_id: "2".to_string(),
            cli_msg_id: "2".to_string(),
            conv_id: "g1".to_string(),
            sender_id: "2".to_string(),
            sender_name: "Peer".to_string(),
            content: "Xem bài này hay nè\n──\nGitHub Repository Title\nLine one summary".to_string(),
            thumb_url: String::new(),
            file_url: "https://github.com/xomno01/LVZ".to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 200,
            is_self: true,
            msg_type: "chat.recommended".to_string(),
        };
        let scard = parse_link_card_view(&structured).expect("structured link parses");
        assert_eq!(scard.domain, "github.com");
        assert_eq!(scard.caption, "Xem bài này hay nè");
        assert_eq!(scard.title, "GitHub Repository Title");
        assert_eq!(scard.desc, "Line one summary");
    }

    #[test]
    fn scroll_to_bottom_cursor_keeps_messages_visible_and_clamped_offset() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);

        let mut last_label_rect = Rect::NOTHING;
        let mut last_out_rect = Rect::NOTHING;
        let mut last_content_size = Vec2::ZERO;
        let mut last_offset = Vec2::ZERO;

        for frame in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                time: Some(frame as f64 * 0.1),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut sa = ScrollArea::vertical()
                        .id_salt("test-msg-scroll")
                        .max_height(240.0)
                        .stick_to_bottom(true)
                        .animated(false)
                        .auto_shrink([false, false]);
                    if frame == 0 {
                        sa = sa.vertical_scroll_offset(0.0);
                    }
                    let out = sa.show(ui, |ui| {
                        for i in 0..60 {
                            let resp = ui.label(format!("Tin nhắn kiểm tra #{i}"));
                            if i == 59 {
                                last_label_rect = resp.rect;
                            }
                        }
                        if frame == 1 {
                            ui.scroll_to_cursor_animation(
                                Some(Align::BOTTOM),
                                egui::style::ScrollAnimation::none(),
                            );
                        }
                    });
                    last_out_rect = out.inner_rect;
                    last_content_size = out.content_size;
                    last_offset = out.state.offset;
                });
            });
            if frame == 0 {
                assert!(
                    last_content_size.y > 240.0,
                    "expected overflow content_size, got {:?}",
                    last_content_size
                );
            }
        }

        assert!(
            last_content_size.y > 240.0,
            "content_size collapsed after scrolling to bottom: {:?}",
            last_content_size
        );
        assert!(
            last_offset.y.is_finite() && last_offset.y > 0.0,
            "expected positive finite scroll offset, got {:?}",
            last_offset
        );
        let expected_bottom = last_content_size.y - last_out_rect.height();
        assert!(
            (last_offset.y - expected_bottom).abs() <= 16.0,
            "offset {} diverged from bottom {}",
            last_offset.y,
            expected_bottom
        );
        assert!(
            last_label_rect.bottom() <= last_out_rect.bottom() + 20.0
                && last_label_rect.top() >= last_out_rect.top(),
            "newest message rect {:?} not visible inside {:?}",
            last_label_rect,
            last_out_rect
        );
    }

    #[test]
    fn best_preview_thumb_skips_failed_jxl_and_video_mp4_fallback() {
        let mut failed = HashSet::new();
        failed.insert("https://cdn.example/bad.jpg".to_string());

        let mut photo = ChatMessage {
            msg_id: "1".to_string(),
            cli_msg_id: "1".to_string(),
            conv_id: "u1".to_string(),
            sender_id: "u1".to_string(),
            sender_name: "A".to_string(),
            content: "[Hình ảnh]".to_string(),
            thumb_url: "https://cdn.example/photo.jxl?v=1".to_string(),
            file_url: "https://cdn.example/photo_full.jpg".to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "chat.photo".to_string(),
        };
        // Prefers non-JXL file_url when thumb_url is .jxl.
        assert_eq!(
            best_preview_thumb_url(&photo, &failed),
            "https://cdn.example/photo_full.jpg"
        );

        // Falls back to .jxl URL when both thumb_url and file_url are .jxl so protocol resolves /jpg/.
        photo.file_url = "https://photo-stal-13.zdn.vn/gr/jxl/123/full.jxl".to_string();
        assert_eq!(
            best_preview_thumb_url(&photo, &failed),
            "https://cdn.example/photo.jxl?v=1"
        );

        // Skips failed thumb_url and falls back to working file_url.
        photo.thumb_url = "https://cdn.example/bad.jpg".to_string();
        photo.file_url = "https://cdn.example/photo_full.jpg".to_string();
        assert_eq!(
            best_preview_thumb_url(&photo, &failed),
            "https://cdn.example/photo_full.jpg"
        );

        let video = ChatMessage {
            msg_type: "chat.video.msg".to_string(),
            thumb_url: "https://cdn.example/bad.jpg".to_string(),
            file_url: "https://cdn.example/clip.mp4".to_string(),
            ..photo
        };
        assert_eq!(best_preview_thumb_url(&video, &failed), "");
    }

    #[test]
    fn cover_uv_rect_preserves_aspect_ratio_inside_unit_square() {
        let uv_wide = cover_uv_rect(Vec2::new(200.0, 100.0), Vec2::new(100.0, 100.0));
        assert!((uv_wide.min.x - 0.25).abs() < 1e-4 && (uv_wide.max.x - 0.75).abs() < 1e-4);
        assert_eq!(uv_wide.min.y, 0.0);
        assert_eq!(uv_wide.max.y, 1.0);

        let uv_tall = cover_uv_rect(Vec2::new(100.0, 200.0), Vec2::new(100.0, 100.0));
        assert_eq!(uv_tall.min.x, 0.0);
        assert_eq!(uv_tall.max.x, 1.0);
        assert!((uv_tall.min.y - 0.25).abs() < 1e-4 && (uv_tall.max.y - 0.75).abs() < 1e-4);

        let uv_eq = cover_uv_rect(Vec2::new(128.0, 128.0), Vec2::new(64.0, 64.0));
        assert_eq!(uv_eq, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)));
    }

    #[test]
    fn format_search_ts_includes_date_for_historical_days() {
        let old_ts_ms = 1_700_000_000_000i64;
        let out = format_search_ts(old_ts_ms);
        assert!(out.contains('/'), "expected date slash in historical timestamp: {out}");
        assert!(out.contains(':'), "expected time colon in timestamp: {out}");
        assert_eq!(format_search_ts(0), "");
    }

    #[test]
    fn classify_image_failure_distinguishes_expired_and_transient() {
        assert_eq!(
            classify_image_failure("img HTTP 404 Not Found"),
            ImageFailKind::Expired
        );
        assert_eq!(
            classify_image_failure("img HTTP 410 Gone"),
            ImageFailKind::Expired
        );
        assert_eq!(
            classify_image_failure("img http err: error sending request for url (https://f101-pmc.example/x.jxl): dns error: failed to lookup address information"),
            ImageFailKind::Expired
        );
        assert_eq!(
            classify_image_failure("img http err: operation timed out"),
            ImageFailKind::TransientError
        );
        assert_eq!(
            classify_image_failure("jxl decode err: corrupt bitstream"),
            ImageFailKind::TransientError
        );
    }

    #[test]
    fn pastel_themes_layout_bounds_clean_at_960x700_and_1280x800() {
        let convs = sample_conversations();
        let long_selected = Conversation {
            id: "g9000000000000000001".to_string(),
            peer_id: "9000000000000000001".to_string(),
            name: "Nhóm thiết kế Pastel Aura — tiêu đề dài kiểm tra responsive 960px & 1280px".to_string(),
            is_group: true,
            is_pinned: true,
            last_message: "Kiểm tra layout bounds".to_string(),
            last_ts: 1796459000000,
            unread_count: 5,
            avatar_url: String::new(),
        };
        let avatar_textures = HashMap::new();
        let failed_images = HashSet::new();

        for preset in [
            ThemePreset::PastelAura,
            ThemePreset::PastelMint,
            ThemePreset::PastelDusk,
        ] {
            let t = preset.spec();
            for (win_w, win_h) in [(960.0_f32, 700.0_f32), (1280.0_f32, 800.0_f32)] {
                let ctx = egui::Context::default();
                install_system_fonts(&ctx, false, false);
                let mut search = String::new();
                let mut filter = ConvFilter::All;
                let mut nav_rect = Rect::NOTHING;
                let mut conv_rect = Rect::NOTHING;
                let mut info_rect = Rect::NOTHING;
                let mut central_rect = Rect::NOTHING;
                let mut header_left = Rect::NOTHING;
                let mut header_right = Rect::NOTHING;

                for _ in 0..3 {
                    let raw = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(win_w, win_h))),
                        ..Default::default()
                    };
                    let _ = ctx.run(raw, |ctx| {
                        nav_rect = egui::SidePanel::left("zalo-nav-rail")
                            .exact_width(64.0)
                            .resizable(false)
                            .show_separator_line(false)
                            .frame(Frame::new().fill(t.rail_bg).inner_margin(Margin::ZERO))
                            .show(ctx, |ui| {
                                if t.has_gradients {
                                    paint_linear_gradient(
                                        ui.painter(),
                                        ui.max_rect(),
                                        &t.rail_stops(),
                                        GradientAxis::Vertical,
                                    );
                                }
                                Frame::new()
                                    .fill(Color32::TRANSPARENT)
                                    .inner_margin(Margin::symmetric(8, 12))
                                    .show(ui, |ui| {
                                        let _ = paint_rail_icon_btn(
                                            ui,
                                            RailIcon::Chat,
                                            "Chat",
                                            true,
                                            &t,
                                        );
                                    });
                            })
                            .response
                            .rect;

                        let out = render_conv_list_side_panel(
                            ctx,
                            &mut search,
                            &mut filter,
                            &convs,
                            Some(&convs[0].id),
                            &avatar_textures,
                            &failed_images,
                            t,
                        );
                        conv_rect = out.panel_rect;

                        info_rect = egui::SidePanel::right("zalo-conv-info")
                            .default_width(300.0)
                            .width_range(260.0..=380.0)
                            .resizable(true)
                            .show_separator_line(false)
                            .frame(Frame::new().fill(t.sidebar_bg).inner_margin(Margin::same(10)))
                            .show(ctx, |ui| {
                                ui.label("Thông tin");
                            })
                            .response
                            .rect;

                        let cp = egui::CentralPanel::default()
                            .frame(Frame::new().fill(t.chat_bg))
                            .show(ctx, |ui| {
                                let actions = render_chat_header_bar(
                                    ui,
                                    Some(&long_selected),
                                    &avatar_textures,
                                    68.5,
                                    &WsStatus::Connected,
                                    "Đang đồng bộ 120 tin",
                                    true,
                                    true,
                                    CallHeaderState::default(),
                                    t,
                                );
                                header_left = actions.left_rect;
                                header_right = actions.right_rect;
                                let canvas = ui.available_rect_before_wrap();
                                if t.has_gradients {
                                    paint_linear_gradient(
                                        ui.painter(),
                                        canvas,
                                        &t.chat_bg_stops(),
                                        GradientAxis::Diagonal,
                                    );
                                }
                            });
                        central_rect = cp.response.rect;
                    });
                }

                assert!(
                    (conv_rect.min.x - nav_rect.max.x).abs() <= 1.0,
                    "{} @ {win_w}x{win_h}: gap between nav and conv",
                    preset.display_name()
                );
                assert!(
                    conv_rect.width() <= 301.0,
                    "{} @ {win_w}x{win_h}: conv sidebar exceeded 300px: {conv_rect:?}",
                    preset.display_name()
                );
                assert!(
                    (central_rect.min.x - conv_rect.max.x).abs() <= 1.0,
                    "{} @ {win_w}x{win_h}: gap between conv and central",
                    preset.display_name()
                );
                assert!(
                    (info_rect.min.x - central_rect.max.x).abs() <= 1.0,
                    "{} @ {win_w}x{win_h}: gap between central and info panel",
                    preset.display_name()
                );
                assert!(
                    header_left.max.x <= header_right.min.x + 1.0,
                    "{} @ {win_w}x{win_h}: header left ({header_left:?}) overlapped right ({header_right:?})",
                    preset.display_name()
                );
                assert!(
                    header_left.width() >= 48.0 && (header_right.min.x - header_left.min.x) >= 48.0,
                    "{} @ {win_w}x{win_h}: header title squeezed below 48px: left={header_left:?} right={header_right:?}",
                    preset.display_name()
                );
                assert!(
                    header_right.max.x <= central_rect.max.x + 1.0,
                    "{} @ {win_w}x{win_h}: header right ({header_right:?}) clipped past central ({central_rect:?})",
                    preset.display_name()
                );
            }
        }
    }

    #[test]
    fn header_sync_dropdown_renders_all_grouped_actions() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let t = ThemePreset::PastelAura.spec();
        let convs = sample_conversations();
        let avatar_textures = HashMap::new();
        let mut sync_pos = Pos2::ZERO;

        // Frame 0: render header to locate the exact "Đồng bộ ▾" pill rect
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1160.0, 740.0))),
                time: Some(0.0),
                ..Default::default()
            },
            |ctx| {
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let actions = render_chat_header_bar(
                        ui,
                        Some(&convs[0]),
                        &avatar_textures,
                        48.2,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        false,
                        CallHeaderState::default(),
                        t,
                    );
                    sync_pos = actions.sync_btn_rect.center();
                });
            },
        );

        // Frame 1: move pointer over "Đồng bộ ▾" so hit-test registers hover
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1160.0, 740.0))),
                time: Some(0.05),
                events: vec![egui::Event::PointerMoved(sync_pos)],
                ..Default::default()
            },
            |ctx| {
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_chat_header_bar(
                        ui,
                        Some(&convs[0]),
                        &avatar_textures,
                        48.2,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        false,
                        CallHeaderState::default(),
                        t,
                    );
                });
            },
        );

        // Frame 2: pointer press on "Đồng bộ ▾"
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1160.0, 740.0))),
                time: Some(0.10),
                events: vec![egui::Event::PointerButton {
                    pos: sync_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_chat_header_bar(
                        ui,
                        Some(&convs[0]),
                        &avatar_textures,
                        48.2,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        false,
                        CallHeaderState::default(),
                        t,
                    );
                });
            },
        );

        // Frame 3: pointer release on "Đồng bộ ▾" -> opens popup (Area runs first-frame sizing pass)
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1160.0, 740.0))),
                time: Some(0.15),
                events: vec![egui::Event::PointerButton {
                    pos: sync_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_chat_header_bar(
                        ui,
                        Some(&convs[0]),
                        &avatar_textures,
                        48.2,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        false,
                        CallHeaderState::default(),
                        t,
                    );
                });
            },
        );

        // Frame 4: Area renders visible popup with all 4 grouped menu actions
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1160.0, 740.0))),
                time: Some(0.20),
                ..Default::default()
            },
            |ctx| {
                let _ = egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = render_chat_header_bar(
                        ui,
                        Some(&convs[0]),
                        &avatar_textures,
                        48.2,
                        &WsStatus::Connected,
                        "Realtime + Đã đồng bộ",
                        false,
                        false,
                        CallHeaderState::default(),
                        t,
                    );
                });
            },
        );

        // Verify popup painted the 4 grouped menu labels across shapes
        let mut texts = Vec::new();
        fn collect_text(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(ts) => out.push(ts.galley.text().to_string()),
                Shape::Vec(v) => {
                    for s in v {
                        collect_text(s, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        let joined = texts.join(" | ");
        assert!(joined.contains("Đồng bộ ĐT"), "missing Đồng bộ ĐT in popup: {joined}");
        assert!(joined.contains("Đồng bộ sâu"), "missing Đồng bộ sâu in popup: {joined}");
        assert!(joined.contains("Làm mới"), "missing Làm mới in popup: {joined}");
        assert!(joined.contains("Test TB"), "missing Test TB in popup: {joined}");
    }

    #[test]
    #[ignore]
    fn render_pastel_ui_preview_png() {
        fn update_tex_cache(
            cache: &mut HashMap<egui::TextureId, (usize, usize, Vec<[u8; 4]>)>,
            delta: &egui::TexturesDelta,
        ) {
            for (id, img_delta) in &delta.set {
                let (w, h, pixels): (usize, usize, Vec<[u8; 4]>) = match &img_delta.image {
                    egui::ImageData::Color(c) => (
                        c.size[0],
                        c.size[1],
                        c.pixels.iter().map(|p| [p.r(), p.g(), p.b(), p.a()]).collect(),
                    ),
                    egui::ImageData::Font(f) => (
                        f.size[0],
                        f.size[1],
                        f.srgba_pixels(None)
                            .map(|p| [p.r(), p.g(), p.b(), p.a()])
                            .collect(),
                    ),
                };
                if let Some([ox, oy]) = img_delta.pos {
                    if let Some((tw, th, buf)) = cache.get_mut(id) {
                        for y in 0..h {
                            for x in 0..w {
                                if ox + x < *tw && oy + y < *th {
                                    buf[(oy + y) * *tw + (ox + x)] = pixels[y * w + x];
                                }
                            }
                        }
                    }
                } else {
                    cache.insert(*id, (w, h, pixels));
                }
            }
            for id in &delta.free {
                cache.remove(id);
            }
        }

        fn rasterize_to_png(
            out_path: &std::path::Path,
            w: usize,
            h: usize,
            bg: Color32,
            primitives: &[egui::ClippedPrimitive],
            tex_cache: &HashMap<egui::TextureId, (usize, usize, Vec<[u8; 4]>)>,
        ) {
            let mut fb = vec![[bg.r(), bg.g(), bg.b(), 255u8]; w * h];
            let sample_tex = |tid: egui::TextureId, u: f32, v: f32| -> [f32; 4] {
                if let Some((tw, th, pix)) = tex_cache.get(&tid) {
                    if *tw == 0 || *th == 0 {
                        return [1.0, 1.0, 1.0, 1.0];
                    }
                    let fx = (u * *tw as f32 - 0.5).clamp(0.0, (*tw as f32 - 1.0).max(0.0));
                    let fy = (v * *th as f32 - 0.5).clamp(0.0, (*th as f32 - 1.0).max(0.0));
                    let x0 = (fx.floor() as usize).min(*tw - 1);
                    let y0 = (fy.floor() as usize).min(*th - 1);
                    let x1 = (x0 + 1).min(*tw - 1);
                    let y1 = (y0 + 1).min(*th - 1);
                    let tx = fx - x0 as f32;
                    let ty = fy - y0 as f32;
                    let p00 = pix[y0 * *tw + x0];
                    let p10 = pix[y0 * *tw + x1];
                    let p01 = pix[y1 * *tw + x0];
                    let p11 = pix[y1 * *tw + x1];
                    let mut out = [0.0f32; 4];
                    for c in 0..4 {
                        let a = p00[c] as f32 * (1.0 - tx) + p10[c] as f32 * tx;
                        let b = p01[c] as f32 * (1.0 - tx) + p11[c] as f32 * tx;
                        out[c] = (a * (1.0 - ty) + b * ty) / 255.0;
                    }
                    out
                } else {
                    [1.0, 1.0, 1.0, 1.0]
                }
            };
            for cp in primitives {
                let egui::epaint::Primitive::Mesh(mesh) = &cp.primitive else {
                    continue;
                };
                let cx0 = (cp.clip_rect.min.x.floor().max(0.0) as i32).min(w as i32);
                let cy0 = (cp.clip_rect.min.y.floor().max(0.0) as i32).min(h as i32);
                let cx1 = (cp.clip_rect.max.x.ceil().min(w as f32) as i32).max(0);
                let cy1 = (cp.clip_rect.max.y.ceil().min(h as f32) as i32).max(0);
                for tri in mesh.indices.as_chunks::<3>().0 {
                    let v0 = &mesh.vertices[tri[0] as usize];
                    let v1 = &mesh.vertices[tri[1] as usize];
                    let v2 = &mesh.vertices[tri[2] as usize];
                    let area = (v1.pos.x - v0.pos.x) * (v2.pos.y - v0.pos.y)
                        - (v1.pos.y - v0.pos.y) * (v2.pos.x - v0.pos.x);
                    if area.abs() < 1e-4 {
                        continue;
                    }
                    let inv = 1.0 / area;
                    let min_x = (v0.pos.x.min(v1.pos.x).min(v2.pos.x).floor() as i32).max(cx0);
                    let max_x = (v0.pos.x.max(v1.pos.x).max(v2.pos.x).ceil() as i32).min(cx1 - 1);
                    let min_y = (v0.pos.y.min(v1.pos.y).min(v2.pos.y).floor() as i32).max(cy0);
                    let max_y = (v0.pos.y.max(v1.pos.y).max(v2.pos.y).ceil() as i32).min(cy1 - 1);
                    if min_x > max_x || min_y > max_y {
                        continue;
                    }
                    for py in min_y..=max_y {
                        let y = py as f32 + 0.5;
                        for px in min_x..=max_x {
                            let x = px as f32 + 0.5;
                            let w0 = ((v1.pos.x - x) * (v2.pos.y - y)
                                - (v1.pos.y - y) * (v2.pos.x - x))
                                * inv;
                            let w1 = ((v2.pos.x - x) * (v0.pos.y - y)
                                - (v2.pos.y - y) * (v0.pos.x - x))
                                * inv;
                            let w2 = 1.0 - w0 - w1;
                            if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                                continue;
                            }
                            let cr = (w0 * v0.color.r() as f32
                                + w1 * v1.color.r() as f32
                                + w2 * v2.color.r() as f32)
                                / 255.0;
                            let cg = (w0 * v0.color.g() as f32
                                + w1 * v1.color.g() as f32
                                + w2 * v2.color.g() as f32)
                                / 255.0;
                            let cb = (w0 * v0.color.b() as f32
                                + w1 * v1.color.b() as f32
                                + w2 * v2.color.b() as f32)
                                / 255.0;
                            let ca = (w0 * v0.color.a() as f32
                                + w1 * v1.color.a() as f32
                                + w2 * v2.color.a() as f32)
                                / 255.0;
                            let u = w0 * v0.uv.x + w1 * v1.uv.x + w2 * v2.uv.x;
                            let v = w0 * v0.uv.y + w1 * v1.uv.y + w2 * v2.uv.y;
                            let texel = sample_tex(mesh.texture_id, u, v);
                            let sr = cr * texel[0];
                            let sg = cg * texel[1];
                            let sb = cb * texel[2];
                            let sa = (ca * texel[3]).clamp(0.0, 1.0);
                            if sa <= 0.002 {
                                continue;
                            }
                            let dst = &mut fb[py as usize * w + px as usize];
                            let inv_a = 1.0 - sa;
                            dst[0] = (sr * 255.0 + dst[0] as f32 * inv_a)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            dst[1] = (sg * 255.0 + dst[1] as f32 * inv_a)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                            dst[2] = (sb * 255.0 + dst[2] as f32 * inv_a)
                                .round()
                                .clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            let raw: Vec<u8> = fb.into_iter().flatten().collect();
            let img = image::RgbaImage::from_raw(w as u32, h as u32, raw).expect("rgba buf");
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            img.save(out_path).expect("save png");
        }

        let out_dir = std::env::var_os("LVZ_PREVIEW_OUT_DIR")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("lvz_pastel_preview"));
        let convs = sample_conversations();
        let avatar_textures = HashMap::new();
        let failed_images = HashSet::new();

        for (preset, filename, show_modal) in [
            (ThemePreset::PastelAura, "pastel_aura_preview.png", false),
            (ThemePreset::PastelDusk, "pastel_dusk_preview.png", false),
            (ThemePreset::PastelAura, "style_studio_preview.png", true),
        ] {
            let ctx = egui::Context::default();
            install_system_fonts(&ctx, false, false);
            let t = preset.spec();
            ctx.set_visuals(build_theme_visuals(t));

            let mut tex_cache = HashMap::new();
            let mut search = String::new();
            let mut filter = ConvFilter::All;
            let mut draft = String::new();
            let w = 1280usize;
            let h = 800usize;
            let mut last_out = None;

            for frame in 0..3 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(w as f32, h as f32),
                        )),
                        time: Some(frame as f64 * 0.25),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::SidePanel::left("zalo-nav-rail")
                            .exact_width(64.0)
                            .resizable(false)
                            .show_separator_line(false)
                            .frame(Frame::new().fill(t.rail_bg).inner_margin(Margin::ZERO))
                            .show(ctx, |ui| {
                                if t.has_gradients {
                                    paint_linear_gradient(
                                        ui.painter(),
                                        ui.max_rect(),
                                        &t.rail_stops(),
                                        GradientAxis::Vertical,
                                    );
                                }
                                Frame::new()
                                    .fill(Color32::TRANSPARENT)
                                    .inner_margin(Margin::symmetric(8, 12))
                                    .show(ui, |ui| {
                                        ui.vertical_centered(|ui| {
                                            render_avatar_with_cache(
                                                ui,
                                                &avatar_textures,
                                                "",
                                                "Anh",
                                                false,
                                                42.0,
                                                Some((
                                                    t.accent,
                                                    t.rail_icon_active_bg,
                                                    t.rail_icon_active_fg,
                                                )),
                                            );
                                            ui.add_space(16.0);
                                            let _ = paint_rail_icon_btn(ui, RailIcon::Search, "", false, &t);
                                            ui.add_space(8.0);
                                            let _ = paint_rail_icon_btn(ui, RailIcon::Chat, "", true, &t);
                                            ui.add_space(8.0);
                                            let _ = paint_rail_icon_btn(ui, RailIcon::Friends, "", false, &t);
                                            ui.add_space(8.0);
                                            let _ = paint_rail_icon_btn(ui, RailIcon::Groups, "", false, &t);
                                            ui.add_space(8.0);
                                            let _ = paint_rail_icon_btn(ui, RailIcon::Theme, "", show_modal, &t);
                                        });
                                    });
                            });

                        let _ = render_conv_list_side_panel(
                            ctx,
                            &mut search,
                            &mut filter,
                            &convs,
                            Some(&convs[0].id),
                            &avatar_textures,
                            &failed_images,
                            t,
                        );

                        egui::CentralPanel::default()
                            .frame(Frame::new().fill(t.chat_bg))
                            .show(ctx, |ui| {
                                let _ = render_chat_header_bar(
                                    ui,
                                    Some(&convs[0]),
                                    &avatar_textures,
                                    48.5,
                                    &WsStatus::Connected,
                                    "Realtime + Đã đồng bộ",
                                    false,
                                    false,
                                    CallHeaderState::default(),
                                    t,
                                );
                                let canvas = ui.available_rect_before_wrap();
                                if t.has_gradients {
                                    paint_linear_gradient(
                                        ui.painter(),
                                        canvas,
                                        &t.chat_bg_stops(),
                                        GradientAxis::Diagonal,
                                    );
                                }
                                let avail_h = (ui.available_height() - 128.0).max(160.0);
                                ScrollArea::vertical()
                                    .max_height(avail_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.add_space(14.0);
                                        for (is_self, msg_txt) in [
                                            (false, "Chào anh! Giao diện Pastel Aura mới nhìn dịu mắt và thoáng hơn hẳn."),
                                            (true, "Đúng rồi em, gradient GPU rất mượt mà, contrast chữ rõ nét và header gọn gàng hơn nhiều!"),
                                            (false, "Nút Đồng bộ gộp menu thả xuống cũng giúp khung chat rộng rãi hẳn ra ở cả 960px."),
                                        ] {
                                            let cr = CornerRadius {
                                                nw: 14,
                                                ne: 14,
                                                sw: if is_self { 14 } else { 5 },
                                                se: if is_self { 5 } else { 14 },
                                            };
                                            let lay = if is_self {
                                                Layout::right_to_left(Align::TOP)
                                            } else {
                                                Layout::left_to_right(Align::TOP)
                                            };
                                            ui.with_layout(lay, |ui| {
                                                ui.add_space(16.0);
                                                let slot = ui.painter().add(Shape::Noop);
                                                let fr = Frame::new()
                                                    .fill(Color32::TRANSPARENT)
                                                    .corner_radius(cr)
                                                    .inner_margin(Margin::symmetric(14, 9))
                                                    .show(ui, |ui| {
                                                        ui.set_max_width(440.0);
                                                        ui.vertical(|ui| {
                                                            ui.label(
                                                                RichText::new(msg_txt).size(13.5).color(
                                                                    if is_self {
                                                                        t.self_bubble_text
                                                                    } else {
                                                                        t.peer_bubble_text
                                                                    },
                                                                ),
                                                            );
                                                            ui.add_space(3.0);
                                                            ui.horizontal(|ui| {
                                                                ui.label(
                                                                    RichText::new("15:54").size(10.5).color(
                                                                        if is_self {
                                                                            t.self_bubble_meta
                                                                        } else {
                                                                            t.peer_bubble_meta
                                                                        },
                                                                    ),
                                                                );
                                                                let _ = paint_ghost_chip(ui, "Trả lời", t.text_muted, t.sidebar_item_hover, 6);
                                                                let _ = paint_ghost_chip(ui, "Chép", t.text_muted, t.sidebar_item_hover, 6);
                                                            });
                                                        });
                                                    });
                                                if is_self && t.has_gradients {
                                                    paint_gradient_card_bg(
                                                        ui.painter(),
                                                        slot,
                                                        fr.response.rect,
                                                        cr,
                                                        &t.self_bubble_stops(),
                                                        GradientAxis::Diagonal,
                                                        Some(Stroke::new(1.0_f32, t.self_bubble_border)),
                                                        Some((t.shadow_color, 10, [0, 2])),
                                                    );
                                                } else {
                                                    paint_elevated_card_bg(
                                                        ui.painter(),
                                                        slot,
                                                        fr.response.rect,
                                                        cr,
                                                        t.peer_bubble_bg,
                                                        Stroke::new(1.0_f32, t.peer_bubble_border),
                                                        Some((t.shadow_color, 10, [0, 2])),
                                                    );
                                                }
                                            });
                                            ui.add_space(8.0);
                                        }
                                    });

                                Frame::new()
                                    .fill(Color32::TRANSPARENT)
                                    .inner_margin(Margin::symmetric(16, 10))
                                    .show(ui, |ui| {
                                        let slot = ui.painter().add(Shape::Noop);
                                                let dock = Frame::new()
                                            .fill(Color32::TRANSPARENT)
                                            .corner_radius(CornerRadius::same(16))
                                            .inner_margin(Margin::symmetric(14, 10))
                                            .show(ui, |ui| {
                                                ui.vertical(|ui| {
                                                    ui.horizontal(|ui| {
                                                        for lbl in ["Ảnh", "File", "Dán (Ctrl+V)", "Emoji", "Sticker", "Bản đồ"] {
                                                            let _ = paint_pill_button(ui, lbl, false, CornerRadius::same(9), &t);
                                                        }
                                                    });
                                                    ui.add_space(7.0);
                                                    ui.horizontal(|ui| {
                                                        let iw = (ui.available_width() - 90.0).max(120.0);
                                                        Frame::new()
                                                            .fill(t.input_bg)
                                                            .stroke(Stroke::new(1.0_f32, t.border))
                                                            .corner_radius(CornerRadius::same(12))
                                                            .inner_margin(Margin::symmetric(10, 6))
                                                            .show(ui, |ui| {
                                                                ui.add(
                                                                    egui::TextEdit::multiline(&mut draft)
                                                                        .frame(false)
                                                                        .hint_text("Nhập tin nhắn tới Nhóm dự án Alpha...")
                                                                        .desired_rows(2)
                                                                        .desired_width((iw - 22.0).max(80.0)),
                                                                );
                                                            });
                                                        let _ = paint_gradient_cta_button(
                                                            ui,
                                                            "Gửi",
                                                            Vec2::new(78.0, 42.0),
                                                            CornerRadius::same(12),
                                                            &t,
                                                        );
                                                    });
                                                });
                                            });
                                        paint_elevated_card_bg(
                                            ui.painter(),
                                            slot,
                                            dock.response.rect,
                                            CornerRadius::same(16),
                                            t.composer_bg,
                                            Stroke::new(1.0_f32, t.border),
                                            Some((t.shadow_color, 14, [0, 3])),
                                        );
                                    });
                            });

                        if show_modal {
                            egui::Window::new("Phong cách giao diện LVZ (Style Studio)")
                                .resizable(false)
                                .collapsible(false)
                                .default_width(736.0)
                                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                                .show(ctx, |ui| {
                                    egui::Grid::new("preview-studio")
                                        .num_columns(3)
                                        .spacing([10.0, 10.0])
                                        .show(ui, |ui| {
                                            for (idx, &p) in ThemePreset::ALL.iter().enumerate() {
                                                let active = p == preset;
                                                Frame::new()
                                                    .fill(if active { t.sidebar_item_selected } else { t.card_bg })
                                                    .stroke(Stroke::new(
                                                        if active { 1.5_f32 } else { 1.0_f32 },
                                                        if active { t.accent } else { t.border },
                                                    ))
                                                    .corner_radius(CornerRadius::same(t.card_radius))
                                                    .inner_margin(Margin::same(9))
                                                    .show(ui, |ui| {
                                                        ui.vertical(|ui| {
                                                            ui.set_width(220.0);
                                                            ui.set_max_width(220.0);
                                                            let (pr, _) = ui.allocate_exact_size(
                                                                Vec2::new(220.0, 54.0),
                                                                Sense::hover(),
                                                            );
                                                            paint_theme_preview(ui.painter(), pr, p, active);
                                                            ui.add_space(5.0);
                                                            ui.allocate_ui_with_layout(
                                                                Vec2::new(220.0, 20.0),
                                                                Layout::right_to_left(Align::Center),
                                                                |ui| {
                                                                    if active {
                                                                        Frame::new()
                                                                            .fill(Color32::from_rgba_unmultiplied(
                                                                                t.online_dot.r(),
                                                                                t.online_dot.g(),
                                                                                t.online_dot.b(),
                                                                                24,
                                                                            ))
                                                                            .corner_radius(CornerRadius::same(8))
                                                                            .inner_margin(Margin::symmetric(6, 2))
                                                                            .show(ui, |ui| {
                                                                                ui.label(
                                                                                    RichText::new("Đang dùng")
                                                                                        .size(10.0)
                                                                                        .strong()
                                                                                        .color(t.online_dot),
                                                                                );
                                                                            });
                                                                    }
                                                                    ui.with_layout(
                                                                        Layout::left_to_right(Align::Center),
                                                                        |ui| {
                                                                            ui.add(
                                                                                egui::Label::new(
                                                                                    RichText::new(p.display_name())
                                                                                        .size(13.0)
                                                                                        .strong()
                                                                                        .color(if active {
                                                                                            t.accent
                                                                                        } else {
                                                                                            t.text_primary
                                                                                        }),
                                                                                )
                                                                                .truncate(),
                                                                            );
                                                                        },
                                                                    );
                                                                },
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(p.tagline()).size(10.5).color(t.text_muted),
                                                                )
                                                                .wrap(),
                                                            );
                                                        });
                                                    });
                                                if idx % 3 == 2 {
                                                    ui.end_row();
                                                }
                                            }
                                        });
                                });
                        }
                    },
                );
                update_tex_cache(&mut tex_cache, &out.textures_delta);
                last_out = Some(out);
            }
            if let Some(out) = last_out {
                let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
                rasterize_to_png(&out_dir.join(filename), w, h, t.chat_bg, &prims, &tex_cache);
            }
        }
    }

    fn test_conv(id: &str, peer_id: &str, is_group: bool) -> Conversation {
        Conversation {
            id: id.to_string(),
            peer_id: peer_id.to_string(),
            name: format!("Conv {id}"),
            is_group,
            is_pinned: false,
            last_message: String::new(),
            last_ts: 1_700_000_000_000,
            unread_count: 0,
            avatar_url: String::new(),
        }
    }

    fn test_msg(
        conv_id: &str,
        msg_id: &str,
        msg_type: &str,
        content: &str,
        thumb_url: &str,
        file_url: &str,
    ) -> ChatMessage {
        ChatMessage {
            msg_id: msg_id.to_string(),
            cli_msg_id: format!("cli-{msg_id}"),
            conv_id: conv_id.to_string(),
            sender_id: "200001".to_string(),
            sender_name: "Peer".to_string(),
            content: content.to_string(),
            thumb_url: thumb_url.to_string(),
            file_url: file_url.to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: false,
            msg_type: msg_type.to_string(),
        }
    }

    #[test]
    fn stale_req_id_responses_are_discarded() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = vec![
            test_conv("1001", "1001", false),
            test_conv("2002", "2002", false),
        ];
        app.select_conversation("1001".to_string());
        while cmd_rx.try_recv().is_ok() {}

        // 1. In-chat search stale req_id ignored, current req_id accepted.
        app.chat_search_query = "hello".to_string();
        app.trigger_in_chat_search();
        let first_req = app.chat_search_req_id;
        app.trigger_in_chat_search();
        let second_req = app.chat_search_req_id;
        assert!(second_req > first_req);

        let _ = ev_tx.send(AppEvent::InChatSearchResults {
            req_id: first_req,
            conv_id: "1001".to_string(),
            query: "hello".to_string(),
            hits: vec![test_msg("1001", "stale1", "webchat", "hello old", "", "")],
        });
        app.drain_events(&ctx);
        assert!(app.chat_search_loading, "stale in-chat search must not clear loading");
        assert!(app.chat_search_hits.is_empty(), "stale in-chat hits must be discarded");

        let _ = ev_tx.send(AppEvent::InChatSearchResults {
            req_id: second_req,
            conv_id: "1001".to_string(),
            query: "hello".to_string(),
            hits: vec![test_msg("1001", "fresh1", "webchat", "hello fresh", "", "")],
        });
        app.drain_events(&ctx);
        assert!(!app.chat_search_loading);
        assert_eq!(app.chat_search_hits.len(), 1);
        assert_eq!(app.chat_search_hits[0].msg_id, "fresh1");

        // 2. Global search stale req_id ignored, current req_id accepted.
        app.global_search_query = "invoice".to_string();
        app.trigger_global_search();
        let g1 = app.global_search_req_id;
        app.trigger_global_search();
        let g2 = app.global_search_req_id;
        let _ = ev_tx.send(AppEvent::GlobalSearchResults {
            req_id: g1,
            query: "invoice".to_string(),
            convs: Vec::new(),
            hits: vec![SearchHit {
                conv_id: "1001".to_string(),
                conv_name: "Conv 1001".to_string(),
                is_group: false,
                msg: test_msg("1001", "old_g", "webchat", "invoice old", "", ""),
            }],
        });
        app.drain_events(&ctx);
        assert!(app.global_search_loading);
        assert!(app.global_search_hits.is_empty());

        let _ = ev_tx.send(AppEvent::GlobalSearchResults {
            req_id: g2,
            query: "invoice".to_string(),
            convs: Vec::new(),
            hits: vec![SearchHit {
                conv_id: "1001".to_string(),
                conv_name: "Conv 1001".to_string(),
                is_group: false,
                msg: test_msg("1001", "new_g", "webchat", "invoice new", "", ""),
            }],
        });
        app.drain_events(&ctx);
        assert!(!app.global_search_loading);
        assert_eq!(app.global_search_hits.len(), 1);
        assert_eq!(app.global_search_hits[0].msg.msg_id, "new_g");

        // 3. LoadMessagesAround ignores stale req_id AND cross-conversation response.
        app.jump_to_message("1001".to_string(), "m50".to_string(), 1_700_000_000_000);
        let around_req = app.load_around_req_id;
        let _ = ev_tx.send(AppEvent::MessagesLoadedAround {
            req_id: around_req.wrapping_sub(1),
            conv_id: "1001".to_string(),
            messages: vec![test_msg("1001", "stale_m", "webchat", "stale", "", "")],
            target_msg_id: "stale_m".to_string(),
        });
        let _ = ev_tx.send(AppEvent::MessagesLoadedAround {
            req_id: around_req,
            conv_id: "2002".to_string(),
            messages: vec![test_msg("2002", "other_m", "webchat", "wrong conv", "", "")],
            target_msg_id: "other_m".to_string(),
        });
        app.drain_events(&ctx);
        assert!(app.viewing_history_window_conv.is_none());
        assert!(!app.messages_by_conv.contains_key("1001"));

        let _ = ev_tx.send(AppEvent::MessagesLoadedAround {
            req_id: around_req,
            conv_id: "1001".to_string(),
            messages: vec![test_msg("1001", "m50", "webchat", "target", "", "")],
            target_msg_id: "m50".to_string(),
        });
        app.drain_events(&ctx);
        assert_eq!(app.viewing_history_window_conv.as_deref(), Some("1001"));
        assert_eq!(
            app.messages_by_conv.get("1001").map(|v| v.len()),
            Some(1)
        );

        // 4. MapPlacesLoaded ignores stale req_id and accepts current req_id.
        let conv = app.conversations[0].clone();
        app.open_map_picker(&conv);
        app.map_search_req_id = app.map_search_req_id.wrapping_add(1);
        let map_req = app.map_search_req_id;
        if let Some(mm) = &mut app.map_modal {
            mm.searching = true;
        }
        let _ = ev_tx.send(AppEvent::MapPlacesLoaded {
            req_id: map_req.wrapping_sub(1),
            query: "old".to_string(),
            places: Ok(vec![PlaceHit {
                display_name: "Stale Place".to_string(),
                lat: 1.0,
                lon: 2.0,
            }]),
        });
        app.drain_events(&ctx);
        assert!(app.map_modal.as_ref().is_some_and(|m| m.searching && m.place_results.is_empty()));

        let _ = ev_tx.send(AppEvent::MapPlacesLoaded {
            req_id: map_req,
            query: "hcm".to_string(),
            places: Ok(vec![PlaceHit {
                display_name: "Ho Chi Minh City".to_string(),
                lat: 10.7769,
                lon: 106.7009,
            }]),
        });
        app.drain_events(&ctx);
        let mm = app.map_modal.as_ref().expect("map modal still open");
        assert!(!mm.searching);
        assert_eq!(mm.place_results.len(), 1);
        assert_eq!(mm.place_results[0].display_name, "Ho Chi Minh City");
    }

    #[test]
    fn switch_conversation_isolates_drafts_clears_staged_photo_and_reply() {
        let ctx = egui::Context::default();
        let (mut app, _ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = vec![
            test_conv("u1", "1", false),
            test_conv("u2", "2", false),
        ];

        app.switch_conversation("u1".to_string());
        app.draft_text = "Tin nhap rieng cho u1".to_string();
        app.reply_target = Some(test_msg("u1", "m1", "webchat", "quote me", "", ""));
        let tex = ctx.load_texture(
            "test-staged",
            ColorImage::from_rgba_unmultiplied([1, 1], &[255, 0, 0, 255]),
            TextureOptions::LINEAR,
        );
        app.staged_photo = Some(StagedPhoto {
            filename: "secret.png".to_string(),
            rgba_bytes: vec![255, 0, 0, 255],
            width: 1,
            height: 1,
            preview_tex: tex,
        });

        app.switch_conversation("u2".to_string());
        assert_eq!(app.selected_conv_id.as_deref(), Some("u2"));
        assert_eq!(app.draft_text, "", "Conv A draft must not leak into Conv B");
        assert!(app.staged_photo.is_none(), "staged photo must clear on switch");
        assert!(app.reply_target.is_none(), "reply target must clear on switch");
        assert_eq!(
            app.drafts_by_conv.get("u1").map(String::as_str),
            Some("Tin nhap rieng cho u1")
        );

        app.draft_text = "Tin nhap cua u2".to_string();
        app.switch_conversation("u1".to_string());
        assert_eq!(app.draft_text, "Tin nhap rieng cho u1");
        assert_eq!(
            app.drafts_by_conv.get("u2").map(String::as_str),
            Some("Tin nhap cua u2")
        );
        assert!(app.staged_photo.is_none());
    }

    #[test]
    fn lightbox_falls_back_from_failed_file_url_to_thumb_url_and_matches_msg_id() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let shared_thumb = "https://cdn.example/shared_thumb.jpg";
        let full_1 = "https://cdn.example/full_1.jpg";
        let full_2 = "https://cdn.example/full_2.jpg";
        let msgs = vec![
            test_msg("u1", "m1", "photo", "[Hình ảnh]", shared_thumb, full_1),
            test_msg("u1", "m2", "chat.photo.hd", "[Hình ảnh]", shared_thumb, full_2),
            test_msg("u1", "m3", "chat.photo", "[Hình ảnh]", "https://cdn.example/t3.jpg", "https://cdn.example/f3.jpg"),
        ];

        app.open_image_lightbox(&msgs, "m2", shared_thumb, full_2);
        let lb = app.lightbox.as_ref().expect("lightbox open");
        assert_eq!(lb.items.len(), 3, "photo and chat.photo.* must be included");
        assert_eq!(lb.index, 1, "must match target item by msg_id before URL");
        assert_eq!(lb.active_url, full_2);
        assert!(lb.loading);

        let first_cmd = cmd_rx.try_recv().expect("initial FetchFullImage sent");
        assert!(matches!(first_cmd, UiCommand::FetchFullImage { url } if url == full_2));

        // Full image fails -> must automatically fall back to distinct valid thumb_url.
        let _ = ev_tx.send(AppEvent::FullImageFailed {
            url: full_2.to_string(),
            error: "HTTP 404".to_string(),
        });
        app.drain_events(&ctx);
        let lb = app.lightbox.as_ref().expect("lightbox still open");
        assert_eq!(lb.active_url, shared_thumb);
        assert!(lb.loading);
        assert!(lb.error.is_none());

        let fb_cmd = cmd_rx.try_recv().expect("fallback FetchFullImage sent");
        assert!(matches!(fb_cmd, UiCommand::FetchFullImage { url } if url == shared_thumb));

        // Fallback also fails -> stops loading and surfaces error without looping.
        let _ = ev_tx.send(AppEvent::FullImageFailed {
            url: shared_thumb.to_string(),
            error: "HTTP 404".to_string(),
        });
        app.drain_events(&ctx);
        let lb = app.lightbox.as_ref().expect("lightbox still open");
        assert!(!lb.loading);
        assert!(lb.error.is_some());
        assert!(cmd_rx.try_recv().is_err(), "must not retry in an infinite loop");
    }

    #[test]
    fn group_members_failed_clears_spinner_and_allows_retry() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let group = test_conv("g42", "42", true);
        app.conversations.push(group.clone());

        app.request_group_members(&group, false);
        assert!(app.group_members_loading.contains("g42"));
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::LoadGroupMembers { conv_id, .. }) if conv_id == "g42"
        ));

        let _ = ev_tx.send(AppEvent::GroupMembersFailed {
            conv_id: "g42".to_string(),
            error: "Mất kết nối máy chủ".to_string(),
        });
        app.drain_events(&ctx);
        assert!(
            !app.group_members_loading.contains("g42"),
            "GroupMembersFailed must clear spinner"
        );
        assert_eq!(
            app.group_members_error.get("g42").map(String::as_str),
            Some("Mất kết nối máy chủ")
        );

        // Retry clears error and re-dispatches LoadGroupMembers.
        app.request_group_members(&group, true);
        assert!(app.group_members_loading.contains("g42"));
        assert!(!app.group_members_error.contains_key("g42"));
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::LoadGroupMembers { conv_id, .. }) if conv_id == "g42"
        ));
    }

    #[test]
    fn profile_validation_rejects_reserved_default_leading_dash_and_active() {
        assert!(validate_new_profile_input("", None).is_err());
        assert!(validate_new_profile_input("   ", None).is_err());
        assert!(validate_new_profile_input("default", None).is_err());
        assert!(validate_new_profile_input("DEFAULT", Some("acc2")).is_err());
        assert!(validate_new_profile_input("-flag", None).is_err());
        assert!(validate_new_profile_input("CON", None).is_err());
        assert!(validate_new_profile_input("nul", None).is_err());
        assert!(validate_new_profile_input("LPT1", None).is_err());
        assert!(validate_new_profile_input("bad/name", None).is_err());
        assert!(validate_new_profile_input("work", Some("WORK")).is_err());
        assert_eq!(
            validate_new_profile_input("Acc_2", Some("work")),
            Ok("acc_2".to_string())
        );

        let saved = vec!["acc2".to_string()];
        let mut recent = HashMap::new();
        recent.insert("acc4".to_string(), Instant::now());
        assert_eq!(
            compute_next_profile_name(&saved, Some("ACC3"), &recent),
            "acc5"
        );
    }

    #[test]
    fn logout_clears_all_caches_and_conv_media_invalidation_respects_remote_syncing() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        let conv = test_conv("u1", "1", false);
        app.conversations.push(conv);
        app.selected_conv_id = Some("u1".to_string());

        let key = ("u1".to_string(), ConvMediaKind::PhotoVideo);
        app.conv_media_loading.insert(key.clone());
        let _ = ev_tx.send(AppEvent::ConversationMediaLoaded {
            conv_id: "u1".to_string(),
            kind: ConvMediaKind::PhotoVideo,
            items: vec![test_msg("u1", "p1", "chat.photo", "[Hình ảnh]", "https://cdn.example/t.jpg", "")],
            total_in_conv: 1,
            remote_syncing: true,
        });
        app.drain_events(&ctx);
        assert!(
            app.conv_media_loading.contains(&key),
            "spinner must stay active while remote_syncing is true"
        );
        assert!(app.conv_media_cache.contains_key(&key));

        let _ = ev_tx.send(AppEvent::ConversationMediaLoaded {
            conv_id: "u1".to_string(),
            kind: ConvMediaKind::PhotoVideo,
            items: vec![test_msg("u1", "p1", "chat.photo", "[Hình ảnh]", "https://cdn.example/t.jpg", "")],
            total_in_conv: 1,
            remote_syncing: false,
        });
        app.drain_events(&ctx);
        assert!(
            !app.conv_media_loading.contains(&key),
            "spinner must clear once remote_syncing is false"
        );

        // Incoming photo message must invalidate PhotoVideo cache for u1.
        let _ = ev_tx.send(AppEvent::IncomingMessage(test_msg(
            "u1",
            "p2",
            "chat.photo",
            "[Hình ảnh]",
            "https://cdn.example/t2.jpg",
            "",
        )));
        app.drain_events(&ctx);
        assert!(
            !app.conv_media_cache.contains_key(&key),
            "incoming photo must invalidate conv_media_cache"
        );

        // Populate caches and verify LoggedOut wipes every one.
        let dummy_tex = ctx.load_texture(
            "dummy",
            ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 255]),
            TextureOptions::LINEAR,
        );
        app.avatar_textures.insert("a".to_string(), dummy_tex.clone());
        app.avatar_order.push_back("a".to_string());
        app.media_textures.insert("m".to_string(), (dummy_tex.clone(), Vec2::splat(1.0)));
        app.media_order.push_back("m".to_string());
        app.osm_textures.insert("o".to_string(), (dummy_tex, Vec2::splat(1.0)));
        app.osm_order.push_back("o".to_string());
        app.requested_images.insert("m:x".to_string());
        app.record_failed_image("bad".to_string(), "HTTP 404".to_string());
        app.record_seen_sent("s1".to_string());
        app.record_expanded_link("l1".to_string());
        app.draft_text = "draft".to_string();
        app.drafts_by_conv.insert("u1".to_string(), "draft".to_string());
        app.logs.push("log line".to_string());
        app.history_loading_convs.insert("u1".to_string());
        app.group_members_error.insert("g1".to_string(), "err".to_string());

        let _ = ev_tx.send(AppEvent::LoggedOut);
        app.drain_events(&ctx);

        assert!(app.avatar_textures.is_empty());
        assert!(app.avatar_order.is_empty());
        assert!(app.media_textures.is_empty());
        assert!(app.media_order.is_empty());
        assert!(app.osm_textures.is_empty());
        assert!(app.osm_order.is_empty());
        assert!(app.requested_images.is_empty());
        assert!(app.failed_images.is_empty());
        assert!(app.failed_image_reasons.is_empty());
        assert!(app.seen_sent.is_empty());
        assert!(app.draft_text.is_empty());
        assert!(app.drafts_by_conv.is_empty());
        assert!(app.staged_photo.is_none());
        assert!(app.logs.is_empty());
        assert!(app.conv_media_cache.is_empty());
        assert!(app.conv_media_loading.is_empty());
        assert!(app.conv_media_notes.is_empty());
        assert!(app.group_members_cache.is_empty());
        assert!(app.group_members_loading.is_empty());
        assert!(app.group_members_error.is_empty());
        assert!(app.expanded_links.is_empty());
        assert!(app.history_loading_convs.is_empty());
    }

    #[test]
    fn wheel_zoom_debounce_and_lightbox_pan_clamp() {
        let mut acc = 0.0_f32;
        assert_eq!(consume_wheel_zoom_steps(&mut acc, 10.0, 24.0, true), 0);
        assert_eq!(consume_wheel_zoom_steps(&mut acc, 16.0, 24.0, true), 1);
        assert_eq!(acc, 0.0, "accumulator resets after emitting step");
        assert_eq!(consume_wheel_zoom_steps(&mut acc, 30.0, 24.0, false), 0);
        assert_eq!(consume_wheel_zoom_steps(&mut acc, -30.0, 24.0, true), -1);

        let clamped_small = clamp_lightbox_pan(
            Vec2::new(500.0, -500.0),
            Vec2::new(300.0, 200.0),
            Vec2::new(800.0, 600.0),
        );
        assert_eq!(clamped_small, Vec2::new(48.0, -48.0));

        let clamped_zoomed = clamp_lightbox_pan(
            Vec2::new(1000.0, -1000.0),
            Vec2::new(1600.0, 1200.0),
            Vec2::new(800.0, 600.0),
        );
        assert_eq!(clamped_zoomed, Vec2::new(448.0, -348.0));
    }

    #[test]
    fn header_with_call_buttons_never_overlaps_on_wide_and_narrow_widths() {
        let convs = sample_conversations();
        let long_conv = Conversation {
            id: convs[0].id.clone(),
            peer_id: convs[0].peer_id.clone(),
            name: "Nguyễn Trần Hoàng Minh Khang Long Tên Rất Dài Để Kiểm Tra Truncate".to_string(),
            is_group: false,
            is_pinned: false,
            last_message: String::new(),
            last_ts: 0,
            unread_count: 0,
            avatar_url: String::new(),
        };
        let avatar_textures = HashMap::new();
        let t = ThemePreset::PastelAura.spec();
        let call_state = CallHeaderState {
            can_call: true,
            is_group: false,
            available: true,
            in_call: false,
        };

        for win_w in [720.0_f32, 480.0, 340.0] {
            let ctx = egui::Context::default();
            install_system_fonts(&ctx, false, false);
            let mut left_rect = Rect::NOTHING;
            let mut right_rect = Rect::NOTHING;
            let mut central_rect = Rect::NOTHING;
            for _ in 0..2 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(win_w, 400.0))),
                        ..Default::default()
                    },
                    |ctx| {
                        let cp = egui::CentralPanel::default().show(ctx, |ui| {
                            let actions = render_chat_header_bar(
                                ui,
                                Some(&long_conv),
                                &avatar_textures,
                                55.0,
                                &WsStatus::Connected,
                                "Realtime + Đã đồng bộ",
                                false,
                                false,
                                call_state,
                                t,
                            );
                            left_rect = actions.left_rect;
                            right_rect = actions.right_rect;
                        });
                        central_rect = cp.response.rect;
                    },
                );
            }
            assert!(
                left_rect.max.x <= right_rect.min.x + 1.0,
                "w={win_w}: left ({left_rect:?}) overlapped right ({right_rect:?})"
            );
            assert!(
                left_rect.width() >= 48.0,
                "w={win_w}: title squeezed below 48px: {left_rect:?}"
            );
            assert!(
                right_rect.max.x <= central_rect.max.x + 1.0,
                "w={win_w}: right controls clipped past panel: right={right_rect:?} panel={central_rect:?}"
            );
        }
    }

    fn simulate_click(
        ctx: &egui::Context,
        screen: Rect,
        pos: Pos2,
        t_base: f64,
        mut draw: impl FnMut(&egui::Context),
    ) {
        for (dt, events) in [
            (0.0, vec![egui::Event::PointerMoved(pos)]),
            (
                0.03,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            (
                0.06,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
        ] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t_base + dt),
                    events,
                    ..Default::default()
                },
                |ctx| draw(ctx),
            );
        }
    }

    #[test]
    fn lightbox_renders_compact_top_bar_and_visible_image_across_sizes_and_themes() {
        let portrait_rgba = vec![210u8; 1536 * 2048 * 4];
        let full_url = "https://cdn.example/portrait_1536x2048.jpg";
        let thumb_url = "https://cdn.example/portrait_thumb.jpg";

        for preset in [
            ThemePreset::PastelAura,
            ThemePreset::ZaloClassic,
            ThemePreset::PastelDusk,
            ThemePreset::ObsidianPrism,
            ThemePreset::NordicSlate,
        ] {
            for (win_w, win_h) in [(1280.0_f32, 800.0_f32), (960.0, 700.0), (640.0, 480.0)] {
                let ctx = egui::Context::default();
                install_system_fonts(&ctx, false, false);
                let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
                app.set_theme(&ctx, preset);
                let msgs = vec![test_msg(
                    "u1",
                    "p1",
                    "chat.photo",
                    "[Hình ảnh] Anh doc 1536x2048",
                    thumb_url,
                    full_url,
                )];
                app.open_image_lightbox(&msgs, "p1", thumb_url, full_url);
                let _ = ev_tx.send(AppEvent::FullImageReady {
                    url: full_url.to_string(),
                    width: 1536,
                    height: 2048,
                    rgba: portrait_rgba.clone(),
                });
                app.drain_events(&ctx);

                let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(win_w, win_h));
                for frame in 0..2 {
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            time: Some(frame as f64 * 0.05),
                            ..Default::default()
                        },
                        |ctx| app.render_image_lightbox(ctx),
                    );
                }

                let lb = app.lightbox.as_ref().expect("lightbox open");
                assert!(
                    lb.last_top_bar_rect.top() <= 1.0,
                    "{} @ {win_w}x{win_h}: top bar shifted down: {:?}",
                    preset.display_name(),
                    lb.last_top_bar_rect
                );
                assert!(
                    lb.last_top_bar_rect.height() < 110.0,
                    "{} @ {win_w}x{win_h}: top bar expanded vertically: {:?}",
                    preset.display_name(),
                    lb.last_top_bar_rect
                );
                assert!(
                    lb.last_top_bar_rect.right() <= win_w + 1.0,
                    "{} @ {win_w}x{win_h}: top bar overflowed width: {:?}",
                    preset.display_name(),
                    lb.last_top_bar_rect
                );
                assert!(
                    (lb.last_view_rect.top() - lb.last_top_bar_rect.bottom()).abs() <= 1.0
                        || lb.last_view_rect.top() >= lb.last_top_bar_rect.bottom() - 0.5,
                    "{} @ {win_w}x{win_h}: view_rect top {:?} invalid vs bar {:?}",
                    preset.display_name(),
                    lb.last_view_rect,
                    lb.last_top_bar_rect
                );
                assert!(
                    (lb.last_view_rect.bottom() - win_h).abs() <= 1.0
                        && lb.last_view_rect.height() > 200.0,
                    "{} @ {win_w}x{win_h}: view_rect didn't span remainder: {:?}",
                    preset.display_name(),
                    lb.last_view_rect
                );

                let img_rect = lb.last_img_rect.expect("image rect must be present");
                assert!(
                    img_rect.width() >= 100.0 && img_rect.height() >= 100.0,
                    "{} @ {win_w}x{win_h}: img_rect too small: {:?}",
                    preset.display_name(),
                    img_rect
                );
                let aspect = img_rect.width() / img_rect.height();
                assert!(
                    (aspect - 1536.0 / 2048.0).abs() < 0.02,
                    "{} @ {win_w}x{win_h}: aspect drifted: {aspect}",
                    preset.display_name()
                );

                // Zoomed + panned image mesh must be clipped to view_rect (never over top bar).
                let tex_id = lb.full_tex.as_ref().expect("full_tex").tex.id();
                let view_rect = lb.last_view_rect;
                if let Some(lb_mut) = &mut app.lightbox {
                    lb_mut.zoom = 3.0;
                    lb_mut.pan = Vec2::new(0.0, -500.0);
                }
                let zoomed_out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        time: Some(0.15),
                        ..Default::default()
                    },
                    |ctx| app.render_image_lightbox(ctx),
                );
                let mut found_img_shape = false;
                for clipped in &zoomed_out.shapes {
                    if let Shape::Mesh(mesh) = &clipped.shape {
                        if mesh.texture_id == tex_id {
                            found_img_shape = true;
                            assert!(
                                clipped.clip_rect.top() >= view_rect.top() - 0.5
                                    && clipped.clip_rect.bottom() <= view_rect.bottom() + 0.5,
                                "{} @ {win_w}x{win_h}: zoomed image clip {:?} bled outside view_rect {:?}",
                                preset.display_name(),
                                clipped.clip_rect,
                                view_rect
                            );
                        }
                    }
                }
                assert!(found_img_shape, "expected zoomed image mesh shape");

                // Reset zoom=1.0: clicking inside image must NOT close; clicking backdrop MUST close.
                if let Some(lb_mut) = &mut app.lightbox {
                    lb_mut.zoom = 1.0;
                    lb_mut.pan = Vec2::ZERO;
                }
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        time: Some(0.20),
                        ..Default::default()
                    },
                    |ctx| app.render_image_lightbox(ctx),
                );
                let click_img_pos = app.lightbox.as_ref().unwrap().last_img_rect.unwrap().center();
                simulate_click(&ctx, screen, click_img_pos, 0.25, |ctx| {
                    app.render_image_lightbox(ctx);
                });
                assert!(
                    app.lightbox.is_some(),
                    "{} @ {win_w}x{win_h}: clicking image should NOT close lightbox",
                    preset.display_name()
                );

                let view_r = app.lightbox.as_ref().unwrap().last_view_rect;
                let cur_img = app.lightbox.as_ref().unwrap().last_img_rect.unwrap();
                let backdrop_pos = Pos2::new(view_r.left() + 10.0, view_r.center().y);
                assert!(!cur_img.contains(backdrop_pos));
                simulate_click(&ctx, screen, backdrop_pos, 0.40, |ctx| {
                    app.render_image_lightbox(ctx);
                });
                assert!(
                    app.lightbox.is_none(),
                    "{} @ {win_w}x{win_h}: clicking backdrop should close lightbox",
                    preset.display_name()
                );
            }
        }

        // Loading & Error cards stay inside view_rect, and tiny height never panics or inverts view_rect.
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        let msgs = vec![test_msg("u1", "p_err", "chat.photo", "", "", full_url)];
        app.open_image_lightbox(&msgs, "p_err", "", full_url);
        let tiny_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 36.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(tiny_screen),
                ..Default::default()
            },
            |ctx| app.render_image_lightbox(ctx),
        );
        let lb = app.lightbox.as_ref().unwrap();
        assert!(lb.last_view_rect.height() >= 0.0, "view_rect height became negative");

        let _ = ev_tx.send(AppEvent::FullImageFailed {
            url: full_url.to_string(),
            error: "HTTP 404 Not Found".to_string(),
        });
        app.drain_events(&ctx);
        let normal_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(normal_screen),
                time: Some(0.1),
                ..Default::default()
            },
            |ctx| app.render_image_lightbox(ctx),
        );
        let lb = app.lightbox.as_ref().unwrap();
        let card_r = lb.last_card_rect.expect("error card rect");
        assert!(lb.last_view_rect.contains_rect(card_r.shrink(1.0)));

        // Background TextEdit must surrender focus and not capture typing while lightbox is open.
        let conv = test_conv("u1", "1", false);
        app.conversations.push(conv);
        app.select_conversation("u1".to_string());
        let draft_id = egui::Id::new(("draft-input", "u1"));
        ctx.memory_mut(|m| m.request_focus(draft_id));
        app.open_image_lightbox(&msgs, "p_err", "", full_url);
        assert!(app.lightbox.is_some());
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(normal_screen),
                time: Some(0.2),
                events: vec![egui::Event::Text("leaked".to_string())],
                ..Default::default()
            },
            |ctx| {
                app.render_main_chat(ctx);
                app.render_image_lightbox(ctx);
            },
        );
        assert!(
            app.draft_text.is_empty(),
            "background draft TextEdit captured input while lightbox was open: {:?}",
            app.draft_text
        );
        assert!(
            ctx.memory(|m| m.focused()).is_none(),
            "lightbox must clear background widget focus"
        );
    }

    #[test]
    fn all_banners_modals_and_media_cards_maintain_non_overlapping_bounds() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let t = ThemePreset::PastelAura.spec();

        // 1. Banners at narrow CentralPanel width (360px).
        let dummy_tex = ctx.load_texture(
            "staged-banner-test",
            ColorImage::from_rgba_unmultiplied([8, 8], &[120u8; 8 * 8 * 4]),
            TextureOptions::LINEAR,
        );
        let staged = StagedPhoto {
            filename: "anh_chup_man_hinh_ten_rat_dai_khong_duoc_tran_nut_xoa_2026_final_v2.png"
                .to_string(),
            rgba_bytes: vec![120u8; 8 * 8 * 4],
            width: 1920,
            height: 1080,
            preview_tex: dummy_tex.clone(),
        };
        let mut call_bounds = (Rect::NOTHING, Rect::NOTHING);
        let mut sync_bounds = (Rect::NOTHING, Rect::NOTHING);
        let mut hist_bounds = (Rect::NOTHING, Rect::NOTHING);
        let mut staged_bounds = (Rect::NOTHING, Rect::NOTHING);
        let mut card_bounds = (Rect::NOTHING, Rect::NOTHING);
        let mut card_rect = Rect::NOTHING;
        let mut panel_rect = Rect::NOTHING;

        let media_msg = test_msg(
            "u1",
            "m_card",
            "chat.photo",
            "[Hình ảnh]",
            "https://cdn.example/t.jpg",
            "https://cdn.example/f.jpg",
        );
        let mut media_textures = HashMap::new();
        media_textures.insert(
            "https://cdn.example/t.jpg".to_string(),
            (dummy_tex, Vec2::new(64.0, 64.0)),
        );
        let failed_images = HashSet::new();
        let failed_reasons = HashMap::new();
        let mut queue_media = Vec::new();

        for frame in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 540.0))),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| {
                    let cp = egui::CentralPanel::default().show(ctx, |ui| {
                        let (_, cl, cr) = render_active_call_banner(
                            ui,
                            "Đang gọi video với Nguyễn Văn A — tên cuộc gọi cực dài kiểm tra truncate",
                            &t,
                        );
                        call_bounds = (cl, cr);
                        let (_, _, sl, sr) = render_mobile_sync_banner(
                            ui,
                            true,
                            "Đang tải và giải mã kho sao lưu CrossDB từ Zalo điện thoại (1250/5000 tin nhắn)...",
                            &t,
                        );
                        sync_bounds = (sl, sr);
                        let (_, hl, hr) = render_history_context_banner(ui, &t);
                        hist_bounds = (hl, hr);
                        let (_, stl, str_r) = render_staged_photo_banner(ui, &staged, &t);
                        staged_bounds = (stl, str_r);

                        let card_resp = ui.scope(|ui| {
                            let ev = render_media_search_card(
                                ui,
                                &media_msg,
                                "Người gửi có tên cực kỳ dài để kiểm tra",
                                78.0,
                                false,
                                &media_textures,
                                &failed_images,
                                &failed_reasons,
                                &t,
                                &mut queue_media,
                            );
                            card_bounds = (ev.footer_ts_rect, ev.footer_btn_rect);
                        });
                        card_rect = card_resp.response.rect;
                    });
                    panel_rect = cp.response.rect;
                },
            );
        }

        for (name, (l, r)) in [
            ("call_banner", call_bounds),
            ("sync_banner", sync_bounds),
            ("hist_banner", hist_bounds),
            ("staged_banner", staged_bounds),
        ] {
            assert!(
                l.max.x <= r.min.x + 1.0,
                "{name}: left {l:?} overlapped right {r:?}"
            );
            assert!(
                r.max.x <= panel_rect.max.x + 1.0,
                "{name}: right {r:?} overflowed panel {panel_rect:?}"
            );
        }
        assert!(
            card_bounds.0.max.x <= card_bounds.1.min.x + 1.0,
            "media card footer ts {:?} overlapped button {:?}",
            card_bounds.0,
            card_bounds.1
        );
        assert!(
            card_bounds.1.max.x <= card_rect.max.x + 1.0,
            "media card button {:?} overflowed card {:?}",
            card_bounds.1,
            card_rect
        );

        // 2. Nav Rail + 3 panes + Info Drawer + Call Header at 780x540 (min_inner_size).
        let (mut app, _ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = sample_conversations();
        app.selected_conv_id = Some(app.conversations[0].id.clone());
        app.show_info_panel = true;
        app.call_available = true;
        let convs = app.conversations.clone();
        let mut nav_top = Rect::NOTHING;
        let mut nav_bot = Rect::NOTHING;
        let mut nav_panel = Rect::NOTHING;
        let mut header_left = Rect::NOTHING;
        let mut header_right = Rect::NOTHING;
        let mut central_r = Rect::NOTHING;

        for frame in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(780.0, 540.0))),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| {
                    let (np, nt, nb) = app.render_nav_rail(ctx, t);
                    nav_panel = np;
                    nav_top = nt;
                    nav_bot = nb;
                    let _ = render_conv_list_side_panel_ex(
                        ctx,
                        &mut app.search_query,
                        &mut app.conv_filter,
                        &convs,
                        app.selected_conv_id.as_deref(),
                        &app.avatar_textures,
                        &app.failed_images,
                        true,
                        t,
                    );
                    app.render_conv_info_panel(ctx, t);
                    let cp = egui::CentralPanel::default().show(ctx, |ui| {
                        let act = render_chat_header_bar(
                            ui,
                            Some(&convs[1]),
                            &app.avatar_textures,
                            52.0,
                            &WsStatus::Connected,
                            "Đang đồng bộ",
                            true,
                            true,
                            CallHeaderState {
                                can_call: true,
                                is_group: true,
                                available: true,
                                in_call: false,
                            },
                            t,
                        );
                        header_left = act.left_rect;
                        header_right = act.right_rect;
                    });
                    central_r = cp.response.rect;
                },
            );
        }
        assert!(
            nav_top.bottom() <= nav_bot.top() + 1.0,
            "Nav rail top {nav_top:?} overlapped bottom {nav_bot:?} at 780x540"
        );
        assert!(
            nav_top.max.x <= nav_panel.max.x + 1.0 && nav_bot.max.x <= nav_panel.max.x + 1.0,
            "Nav rail icons overflowed 64px rail: top={nav_top:?} bot={nav_bot:?}"
        );
        assert!(
            header_left.max.x <= header_right.min.x + 1.0,
            "780x540 header left {header_left:?} overlapped right {header_right:?}"
        );
        assert!(
            header_right.max.x <= central_r.max.x + 1.0,
            "780x540 header right {header_right:?} overflowed central {central_r:?}"
        );

        // 3. Global Search & Style Studio modals stay inside 640x480 viewport.
        app.show_global_search = true;
        app.phone_lookup_result = Some(PhoneLookupUser {
            uid: "998877".to_string(),
            display_name: "Nguyễn Trần Hoàng Minh Khang Tên Siêu Dài Để Test Truncate".to_string(),
            phone: "0912345678".to_string(),
            avatar_url: String::new(),
            status: "Trạng thái dài kiểm tra không đè nút Nhắn tin ngay".to_string(),
        });
        app.global_search_convs = vec![convs[1].clone()];
        app.global_search_hits = vec![SearchHit {
            conv_id: convs[1].id.clone(),
            conv_name: convs[1].name.clone(),
            is_group: true,
            msg: test_msg(
                &convs[1].id,
                "h1",
                "webchat",
                "https://example.com/very/long/url/without/spaces/to/verify/wrapping/inside/global/search/modal",
                "",
                "",
            ),
        }];
        let small_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0));
        for frame in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(small_screen),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| {
                    app.render_global_search_modal(ctx);
                },
            );
        }
        let gs_id = egui::Id::new("Tìm kiếm chung & tra số điện thoại");
        if let Some(gs_rect) = ctx.memory(|m| m.area_rect(gs_id)) {
            assert!(
                gs_rect.width() <= 640.0 && gs_rect.height() <= 480.0,
                "Global Search exceeded 640x480: {gs_rect:?}"
            );
        }

        app.show_global_search = false;
        app.show_theme_modal = true;
        for frame in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(small_screen),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| {
                    app.render_theme_modal(ctx);
                },
            );
        }
        let studio_id = egui::Id::new("Phong cách giao diện LVZ (Style Studio)");
        let studio_rect = ctx
            .memory(|m| m.area_rect(studio_id))
            .expect("Style Studio area rect");
        assert!(
            studio_rect.left() >= -1.0
                && studio_rect.right() <= 641.0
                && studio_rect.top() >= -1.0
                && studio_rect.bottom() <= 481.0,
            "Style Studio clipped out of 640x480 viewport: {studio_rect:?}"
        );
    }

    #[test]
    fn local_photo_preview_displays_in_bubble_and_lightbox_and_merges_ws_url() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let conv = test_conv("u1", "1", false);
        app.conversations.push(conv);
        app.select_conversation("u1".to_string());
        while cmd_rx.try_recv().is_ok() {}

        let local_key = "local://photo/srv-99";
        let _ = ev_tx.send(AppEvent::ImageReady {
            url: local_key.to_string(),
            width: 80,
            height: 60,
            rgba: vec![180u8; 80 * 60 * 4],
            is_avatar: false,
        });
        let mut sent_msg = test_msg("u1", "srv-99", "chat.photo", "[Hình ảnh] test.png", local_key, "");
        sent_msg.cli_msg_id = "cli-99".to_string();
        sent_msg.is_self = true;
        let _ = ev_tx.send(AppEvent::MessageSent(sent_msg));
        app.drain_events(&ctx);

        let msgs = app.messages_by_conv.get("u1").unwrap().clone();
        assert_eq!(
            best_preview_thumb_url_in_cache(&msgs[0], &app.failed_images, Some(&app.media_textures)),
            local_key
        );

        app.request_image_once(local_key, false);
        assert!(cmd_rx.try_recv().is_err(), "local:// must not trigger FetchImage");

        app.open_image_lightbox(&msgs, "srv-99", local_key, "");
        let lb = app.lightbox.as_ref().expect("lightbox open for local://");
        assert_eq!(lb.active_url, local_key);
        assert!(!lb.loading);
        assert!(lb.error.is_none());
        assert!(cmd_rx.try_recv().is_err(), "local:// lightbox must not fetch HTTP");

        // WS echo arrives with real CDN URLs for same cli_msg_id -> must merge into existing entry.
        let mut ws_echo = test_msg(
            "u1",
            "srv-99",
            "chat.photo",
            "[Hình ảnh] test.png",
            "https://cdn.example/real_thumb.jpg",
            "https://cdn.example/real_full.jpg",
        );
        ws_echo.cli_msg_id = "cli-99".to_string();
        ws_echo.is_self = true;
        let _ = ev_tx.send(AppEvent::IncomingMessage(ws_echo));
        app.drain_events(&ctx);

        let updated = &app.messages_by_conv.get("u1").unwrap()[0];
        assert_eq!(updated.thumb_url, "https://cdn.example/real_thumb.jpg");
        assert_eq!(updated.file_url, "https://cdn.example/real_full.jpg");
    }

    #[test]
    fn message_removed_before_active_lightbox_index_shifts_index_without_stale_display() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let msgs = vec![
            test_msg("u1", "p1", "chat.photo", "one", "https://cdn.example/t1.jpg", "https://cdn.example/f1.jpg"),
            test_msg("u1", "p2", "chat.photo", "two", "https://cdn.example/t2.jpg", "https://cdn.example/f2.jpg"),
            test_msg("u1", "p3", "chat.photo", "three", "https://cdn.example/t3.jpg", "https://cdn.example/f3.jpg"),
        ];
        app.open_image_lightbox(&msgs, "p3", "https://cdn.example/t3.jpg", "https://cdn.example/f3.jpg");
        while cmd_rx.try_recv().is_ok() {}
        let _ = ev_tx.send(AppEvent::FullImageReady {
            url: "https://cdn.example/f3.jpg".to_string(),
            width: 100,
            height: 100,
            rgba: vec![255u8; 100 * 100 * 4],
        });
        app.drain_events(&ctx);

        // Remove p1 (before active index 2) -> active index must shift to 1, keeping p3 active!
        let _ = ev_tx.send(AppEvent::MessageRemoved {
            conv_id: "u1".to_string(),
            msg_id: "p1".to_string(),
        });
        app.drain_events(&ctx);
        let lb = app.lightbox.as_ref().expect("lightbox stays open");
        assert_eq!(lb.items.len(), 2);
        assert_eq!(lb.index, 1);
        assert_eq!(lb.items[lb.index].msg_id, "p3");
        assert_eq!(lb.active_url, "https://cdn.example/f3.jpg");
        assert!(cmd_rx.try_recv().is_err(), "no re-fetch when active item unchanged");

        // Now remove active item p3 -> switches to remaining item p2.
        let _ = ev_tx.send(AppEvent::MessageRemoved {
            conv_id: "u1".to_string(),
            msg_id: "p3".to_string(),
        });
        app.drain_events(&ctx);
        let lb = app.lightbox.as_ref().expect("lightbox stays open on p2");
        assert_eq!(lb.items.len(), 1);
        assert_eq!(lb.index, 0);
        assert_eq!(lb.items[0].msg_id, "p2");
        assert_eq!(lb.active_url, "https://cdn.example/f2.jpg");
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::FetchFullImage { url }) if url == "https://cdn.example/f2.jpg"
        ));
    }

    #[test]
    fn full_image_ready_clears_failed_images_and_per_item_failed_urls_persist_across_switches() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let f1 = "https://cdn.example/dead_f1.jpg";
        let t1 = "https://cdn.example/ok_t1.jpg";
        let f2 = "https://cdn.example/f2.jpg";
        let t2 = "https://cdn.example/t2.jpg";
        let msgs = vec![
            test_msg("u1", "m1", "chat.photo", "m1", t1, f1),
            test_msg("u1", "m2", "chat.photo", "m2", t2, f2),
        ];

        app.open_image_lightbox(&msgs, "m1", t1, f1);
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::FetchFullImage { url }) if url == f1
        ));

        // f1 fails -> falls back to t1 and records f1 failure.
        let _ = ev_tx.send(AppEvent::FullImageFailed {
            url: f1.to_string(),
            error: "HTTP 404".to_string(),
        });
        app.drain_events(&ctx);
        assert!(app.failed_images.contains(f1));
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::FetchFullImage { url }) if url == t1
        ));

        // Switch Next -> Prev back to m1: must NOT re-request dead f1!
        app.switch_lightbox_index(1);
        while cmd_rx.try_recv().is_ok() {}
        app.switch_lightbox_index(0);
        let cmd = cmd_rx.try_recv().expect("m1 switch fetches t1 directly");
        assert!(matches!(cmd, UiCommand::FetchFullImage { url } if url == t1));

        // Mark t1 previously failed in chat tile cache, then FullImageReady for t1 must clear it!
        app.record_failed_image(t1.to_string(), "timeout".to_string());
        assert!(app.failed_images.contains(t1));
        let _ = ev_tx.send(AppEvent::FullImageReady {
            url: format!(" {t1} "),
            width: 64,
            height: 64,
            rgba: vec![255u8; 64 * 64 * 4],
        });
        app.drain_events(&ctx);
        assert!(
            !app.failed_images.contains(t1),
            "FullImageReady must clear failed_images entry"
        );
    }

    #[test]
    fn global_search_lightbox_scopes_by_conv_id_and_disambiguates_msg_id_collisions() {
        let (mut app, _ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        let m1 = test_msg(
            "u1",
            "dup-1",
            "PHOTO",
            "[Hình ảnh] conv 1",
            "https://cdn.example/u1_t.jpg",
            "https://cdn.example/u1_f.jpg",
        );
        let m2 = test_msg(
            "u2",
            "dup-1",
            "chat.photo.HD",
            "[Hình ảnh] conv 2",
            "https://cdn.example/u2_t.jpg",
            "https://cdn.example/u2_f.jpg",
        );
        assert!(is_visual_media_msg(&m1));
        assert!(is_visual_media_msg(&m2));
        assert!(is_visual_media_msg(&test_msg("u2", "v1", "chat.Video.Msg", "", "", "")));
        assert!(is_jxl_url("https://photo-stal-13.zdn.vn/gr/jxl/12345"));

        app.open_image_lightbox_scoped(
            &[m1, m2],
            "u2",
            "dup-1",
            "https://cdn.example/u2_t.jpg",
            "https://cdn.example/u2_f.jpg",
        );
        let lb = app.lightbox.as_ref().expect("lightbox open");
        assert_eq!(lb.items.len(), 1);
        assert_eq!(lb.items[0].conv_id, "u2");
        assert_eq!(lb.active_url, "https://cdn.example/u2_f.jpg");
        assert!(matches!(
            cmd_rx.try_recv().ok(),
            Some(UiCommand::FetchFullImage { url }) if url == "https://cdn.example/u2_f.jpg"
        ));
    }

    #[test]
    fn update_modal_and_banner_render_within_viewports_and_transition_states() {
        let ctx = egui::Context::default();
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        let release = UpdateReleaseInfo {
            version: "0.11.0".to_string(),
            tag_name: "v0.11.0".to_string(),
            title: "LVZ v0.11.0 — Auto Update".to_string(),
            published_at: "10/12/2026 23:15".to_string(),
            html_url: "https://github.com/xomno01/LVZ/releases/tag/v0.11.0".to_string(),
            body_markdown: "## Điểm mới\n- Tự động dò cập nhật GitHub".to_string(),
            changelog_lines: vec![
                ChangelogLine::Heading("Điểm mới".to_string()),
                ChangelogLine::Bullet("Tự động dò cập nhật từ GitHub Releases".to_string()),
                ChangelogLine::Bullet("Hiển thị log thay đổi trực tiếp trong app".to_string()),
            ],
            short_highlight: "Tự động dò cập nhật từ GitHub Releases".to_string(),
            asset_name: "LVZ-Setup-0.11.0-x64.exe".to_string(),
            download_url: "https://github.com/xomno01/LVZ/releases/download/v0.11.0/LVZ-Setup-0.11.0-x64.exe".to_string(),
            asset_size: 5_600_000,
            sha256_hex: Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string()),
        };

        let _ = ev_tx.send(AppEvent::UpdateCheckStarted { manual: false });
        app.drain_events(&ctx);
        assert_eq!(app.update_state, UpdateUiState::Checking);

        let _ = ev_tx.send(AppEvent::UpdateAvailable {
            release: Box::new(release.clone()),
            manual: true,
        });
        app.drain_events(&ctx);
        assert_eq!(app.update_state, UpdateUiState::Available);
        assert!(app.update_release.is_some());
        assert!(!app.update_banner_dismissed);

        app.show_update_modal = true;
        for (preset, screen_w, screen_h) in [
            (ThemePreset::ObsidianPrism, 640.0, 480.0),
            (ThemePreset::PastelAura, 780.0, 540.0),
        ] {
            app.set_theme(&ctx, preset);
            let t = preset.spec();
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(screen_w, screen_h));
            let mut banner_left = Rect::NOTHING;
            let mut banner_right = Rect::NOTHING;
            for frame in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        time: Some(frame as f64 * 0.05),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let (_, _, lr, rr) = render_update_available_banner(
                                ui,
                                &release,
                                &app.update_state,
                                &t,
                            );
                            banner_left = lr;
                            banner_right = rr;
                        });
                        app.render_update_modal(ctx);
                    },
                );
            }
            assert!(
                banner_left.right() <= banner_right.left() + 1.0,
                "Update banner overlapped ({preset:?}): left={banner_left:?}, right={banner_right:?}"
            );
            let modal_rect = ctx
                .memory(|m| m.area_rect(egui::Id::new("Cập nhật LVZ")))
                .expect("Update modal area rect");
            assert!(
                modal_rect.left() >= -1.0
                    && modal_rect.right() <= screen_w + 1.0
                    && modal_rect.top() >= -1.0
                    && modal_rect.bottom() <= screen_h + 1.0,
                "Update modal exceeded viewport ({screen_w}x{screen_h}): {modal_rect:?}"
            );
        }

        let _ = ev_tx.send(AppEvent::UpdateDownloadProgress {
            downloaded: 2_800_000,
            total: 5_600_000,
        });
        app.drain_events(&ctx);
        assert_eq!(
            app.update_state,
            UpdateUiState::Downloading {
                downloaded: 2_800_000,
                total: 5_600_000,
            }
        );

        let _ = ev_tx.send(AppEvent::UpdateReadyToInstall {
            installer_path: PathBuf::from(r"C:\Temp\LVZ-Setup-0.11.0-x64.exe"),
            version: "0.11.0".to_string(),
            sha256_verified: true,
        });
        app.drain_events(&ctx);
        assert!(matches!(
            &app.update_state,
            UpdateUiState::ReadyToInstall { version, sha256_verified: true, .. } if version == "0.11.0"
        ));
    }

    #[test]
    fn ai_optional_popup_gradient_card_and_workspace_layout_no_overflow() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = sample_conversations();

        // Boot optional AI runtime (not installed by default -> optional prompt visible)
        let _ = ev_tx.send(AppEvent::AiRuntimeBooted {
            addon_installed: false,
            addon_path: None,
            adjacent_path: None,
            settings: Box::new(AiAddonSettings {
                enabled: true,
                model: "gpt-6.1-sol".to_string(),
                ..AiAddonSettings::default()
            }),
            history: Vec::new(),
        });
        let _ = ev_tx.send(AppEvent::AiAddonAssetDiscovered {
            asset: Some(Box::new(AiAddonAssetInfo {
                version: "0.12.0".to_string(),
                tag_name: "v0.12.0".to_string(),
                asset_name: "LVZ-AI-0.12.0-x64.exe".to_string(),
                download_url: "https://github.com/xomno01/LVZ/releases/download/v0.12.0/LVZ-AI-0.12.0-x64.exe".to_string(),
                asset_size: 2_450_000,
                sha256_hex: None,
            })),
            manual: false,
        });
        app.drain_events(&ctx);
        app.show_ai_modal = true;
        app.ai_draft_settings = app.ai_settings.clone();

        for (preset, w, h) in [
            (ThemePreset::ObsidianPrism, 640.0, 480.0),
            (ThemePreset::PastelAura, 780.0, 540.0),
        ] {
            app.set_theme(&ctx, preset);
            for frame in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                        time: Some(frame as f64 * 0.05),
                        ..Default::default()
                    },
                    |ctx| {
                        app.render_ai_setup_modal(ctx);
                    },
                );
            }
            let modal_rect = ctx
                .memory(|m| m.area_rect(egui::Id::new("Trợ lý AI OpenAI (Tùy chọn mở rộng)")))
                .expect("AI setup modal rect");
            assert!(
                modal_rect.left() >= -1.0
                    && modal_rect.right() <= w + 1.0
                    && modal_rect.top() >= -1.0
                    && modal_rect.bottom() <= h + 1.0,
                "AI setup modal overflowed {w}x{h}: {modal_rect:?}"
            );
        }

        // Test streaming delta -> completed flow with citation & exported file
        app.show_ai_modal = false;
        app.selected_conv_id = Some(AI_CONV_ID.to_string());
        let _ = ev_tx.send(AppEvent::AiTaskStarted {
            record: Box::new(AiMessageRecord {
                id: "ai_u_1_1796900000000".to_string(),
                role: "user".to_string(),
                mode: "web_search".to_string(),
                content: "Tìm tin công nghệ hôm nay".to_string(),
                attachment_name: String::new(),
                attachment_path: String::new(),
                image_path: String::new(),
                file_path: String::new(),
                file_name: String::new(),
                file_size: 0,
                citations: Vec::new(),
                timestamp_ms: 1796900000000,
                is_error: false,
                streaming: false,
            }),
        });
        app.drain_events(&ctx);
        assert_eq!(app.ai_messages.len(), 2);
        assert!(app.ai_messages[1].streaming);

        let _ = ev_tx.send(AppEvent::AiTaskDelta {
            req_id: 1,
            delta: "Đang tổng hợp ".to_string(),
        });
        app.drain_events(&ctx);
        assert_eq!(app.ai_messages[1].content, "Đang tổng hợp ");

        let _ = ev_tx.send(AppEvent::AiTaskCompleted {
            req_id: 1,
            record: Box::new(AiMessageRecord {
                id: "ai_a_1_1796900001000".to_string(),
                role: "assistant".to_string(),
                mode: "web_search".to_string(),
                content: "Tóm tắt hoàn chỉnh.".to_string(),
                attachment_name: String::new(),
                attachment_path: String::new(),
                image_path: String::new(),
                file_path: r"C:\Temp\bao_cao.docx".to_string(),
                file_name: "bao_cao.docx".to_string(),
                file_size: 14_320,
                citations: vec![crate::models::AiCitation {
                    title: "OpenAI News".to_string(),
                    url: "https://openai.com/news".to_string(),
                }],
                timestamp_ms: 1796900001000,
                is_error: false,
                streaming: false,
            }),
        });
        app.drain_events(&ctx);
        assert!(app.ai_active_req_id.is_none());
        assert!(!app.ai_messages[1].streaming);
        assert_eq!(app.ai_messages[1].citations.len(), 1);

        // Render full 3-pane workspace with standout gradient AI card & header at 1024x680
        app.set_theme(&ctx, ThemePreset::ObsidianPrism);
        let t = app.theme.spec();
        let mut header_left = Rect::NOTHING;
        let mut header_right = Rect::NOTHING;
        let mut central_rect = Rect::NOTHING;
        for frame in 0..2 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 680.0))),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| {
                    let ai_card = AiSidebarCardState {
                        visible: true,
                        addon_installed: true,
                        enabled: true,
                        busy: false,
                        model_label: "gpt-6.1-sol".to_string(),
                    };
                    let empty_muted = BTreeSet::new();
                    let _ = render_conv_list_side_panel_with_ai(
                        ctx,
                        &mut app.search_query,
                        &mut app.conv_filter,
                        &app.conversations,
                        app.selected_conv_id.as_deref(),
                        &app.avatar_textures,
                        &app.failed_images,
                        &empty_muted,
                        true,
                        Some(&ai_card),
                        t,
                    );
                    let cp = egui::CentralPanel::default().show(ctx, |ui| {
                        let ha = render_chat_header_bar_ex(
                            ui,
                            None,
                            &app.avatar_textures,
                            64.0,
                            &WsStatus::Connected,
                            "",
                            false,
                            false,
                            CallHeaderState::default(),
                            Some(AiHeaderState {
                                is_ai_conv: true,
                                show_header_ai_btn: true,
                                addon_installed: true,
                                enabled: true,
                            }),
                            false,
                            t,
                        );
                        header_left = ha.left_rect;
                        header_right = ha.right_rect;
                        app.render_ai_workspace_pane(ctx, ui, t);
                    });
                    central_rect = cp.response.rect;
                },
            );
        }
        assert!(
            header_left.max.x <= header_right.min.x + 1.0,
            "AI header left {header_left:?} overlapped right {header_right:?}"
        );
        assert!(
            header_right.max.x <= central_rect.max.x + 1.0,
            "AI header right {header_right:?} overflowed {central_rect:?}"
        );
    }

    fn collect_painted_texts(out: &egui::FullOutput) -> String {
        fn walk(shape: &Shape, buf: &mut Vec<String>) {
            match shape {
                Shape::Text(ts) => buf.push(ts.galley.text().to_string()),
                Shape::Vec(v) => {
                    for s in v {
                        walk(s, buf);
                    }
                }
                _ => {}
            }
        }
        let mut buf = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, &mut buf);
        }
        buf.join(" | ")
    }

    #[test]
    fn pin_lock_screen_fails_closed_hides_chat_and_fits_viewports() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = sample_conversations();
        app.selected_conv_id = Some(app.conversations[0].id.clone());

        let _ = ev_tx.send(AppEvent::PinStateChanged(PinStatusSnapshot {
            has_pin: true,
            enabled: true,
            locked: true,
            auto_lock_secs: 300,
            failed_attempts: 0,
            cooldown_remaining_secs: 0,
            recovery_qr_active: false,
            locked_uid: "100001".to_string(),
            recovery_error: None,
        }));
        app.drain_events(&ctx);

        // Sanitize 5-digit PIN input strictly to ASCII digits max 5 chars
        app.pin_unlock_input = "12a3b4567".to_string();
        sanitize_5_digit_input(&mut app.pin_unlock_input);
        assert_eq!(app.pin_unlock_input, "12345");
        app.pin_unlock_input = "123".to_string();

        for (preset, w, h) in [
            (ThemePreset::ObsidianPrism, 640.0, 480.0),
            (ThemePreset::PastelAura, 780.0, 540.0),
        ] {
            app.set_theme(&ctx, preset);
            let mut last_out = None;
            for frame in 0..2 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                        time: Some(frame as f64 * 0.05),
                        events: vec![egui::Event::Key {
                            key: egui::Key::Escape,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        }],
                        ..Default::default()
                    },
                    |ctx| {
                        app.render_app_frame(ctx);
                    },
                );
                last_out = Some(out);
            }
            assert!(app.is_pin_locked(), "Escape must never dismiss lock screen");
            assert!(
                ctx.memory(|m| m.area_rect(egui::Id::new("zalo-conv-list"))).is_none(),
                "zalo-conv-list must never render while PIN locked at {w}x{h}"
            );
            let texts = collect_painted_texts(last_out.as_ref().expect("frame output"));
            assert!(texts.contains("LVZ đang được khóa"), "missing lock title: {texts}");
            assert!(texts.contains("● ● ● ○ ○"), "missing 5-dot PIN indicator: {texts}");
            assert!(texts.contains("Mở khóa"), "missing unlock button: {texts}");
            assert!(
                !texts.contains("Nhóm dự án Alpha"),
                "locked conversation leaked in painted text: {texts}"
            );
        }

        // Cooldown error state renders countdown clearly
        let _ = ev_tx.send(AppEvent::PinVerifyFailed {
            error: "Sai mã PIN.".to_string(),
            state: PinStatusSnapshot {
                has_pin: true,
                enabled: true,
                locked: true,
                auto_lock_secs: 300,
                failed_attempts: 4,
                cooldown_remaining_secs: 15,
                recovery_qr_active: false,
                locked_uid: "100001".to_string(),
                recovery_error: None,
            },
        });
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                time: Some(0.2),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        assert!(app.pin_unlock_input.is_empty());
        let texts = collect_painted_texts(&out);
        assert!(texts.contains("thử lại sau 15 giây"), "missing cooldown banner: {texts}");
    }

    #[test]
    fn pin_qr_recovery_view_hides_chat_and_fits_viewports() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.conversations = sample_conversations();
        app.auth_phase = AuthPhase::WaitingScan;
        let qr_img = ColorImage::from_rgba_unmultiplied([4, 4], &[255u8; 4 * 4 * 4]);
        app.qr_texture = Some(ctx.load_texture("test-recovery-qr", qr_img, TextureOptions::NEAREST));

        let _ = ev_tx.send(AppEvent::PinStateChanged(PinStatusSnapshot {
            has_pin: true,
            enabled: true,
            locked: true,
            auto_lock_secs: 300,
            failed_attempts: 0,
            cooldown_remaining_secs: 0,
            recovery_qr_active: true,
            locked_uid: "100001".to_string(),
            recovery_error: None,
        }));
        app.drain_events(&ctx);

        for (preset, w, h) in [
            (ThemePreset::ObsidianPrism, 640.0, 480.0),
            (ThemePreset::PastelAura, 780.0, 540.0),
        ] {
            app.set_theme(&ctx, preset);
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                    time: Some(0.1),
                    ..Default::default()
                },
                |ctx| app.render_app_frame(ctx),
            );
            assert!(
                ctx.memory(|m| m.area_rect(egui::Id::new("zalo-conv-list"))).is_none(),
                "zalo-conv-list must stay hidden during QR recovery at {w}x{h}"
            );
            let texts = collect_painted_texts(&out);
            assert!(
                texts.contains("100% tin nhắn và dữ liệu cũ được giữ nguyên"),
                "missing data preservation notice: {texts}"
            );
            assert!(texts.contains("Làm mới QR"), "missing refresh QR button: {texts}");
            assert!(texts.contains("Quay lại nhập PIN"), "missing back button: {texts}");
            assert!(texts.contains("Đăng xuất hẳn"), "missing logout button: {texts}");
            assert!(!texts.contains("Nhóm dự án Alpha"), "leaked conv in QR recovery: {texts}");
        }
    }

    #[test]
    fn pin_settings_modal_and_slider_fit_640x480_and_780x540() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, _ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.open_pin_settings_modal();

        for (preset, w, h) in [
            (ThemePreset::ObsidianPrism, 640.0, 480.0),
            (ThemePreset::PastelAura, 780.0, 540.0),
        ] {
            app.set_theme(&ctx, preset);
            let mut last_out = None;
            for frame in 0..3 {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                        time: Some(frame as f64 * 0.05),
                        ..Default::default()
                    },
                    |ctx| app.render_pin_settings_modal(ctx),
                );
                last_out = Some(out);
            }
            let modal_rect = ctx
                .memory(|m| m.area_rect(egui::Id::new("Khóa mã PIN 5 số & Tự động khóa")))
                .expect("PIN settings modal rect");
            assert!(
                modal_rect.left() >= -1.0
                    && modal_rect.right() <= w + 1.0
                    && modal_rect.top() >= -1.0
                    && modal_rect.bottom() <= h + 1.0,
                "PIN settings modal overflowed {w}x{h}: {modal_rect:?}"
            );
            let texts = collect_painted_texts(last_out.as_ref().expect("modal out"));
            assert!(texts.contains("5 phút"), "expected Vietnamese timeout label: {texts}");
            assert!(!texts.contains("3.000"), "slider must not print raw floats: {texts}");
        }
    }

    #[test]
    fn pin_idle_auto_lock_and_ai_presets_behave_correctly() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();

        let _ = ev_tx.send(AppEvent::PinStateChanged(PinStatusSnapshot {
            has_pin: true,
            enabled: true,
            locked: false,
            auto_lock_secs: 30,
            failed_attempts: 0,
            cooldown_remaining_secs: 0,
            recovery_qr_active: false,
            locked_uid: "100001".to_string(),
            recovery_error: None,
        }));
        app.drain_events(&ctx);

        // User activity resets idle timer even if elapsed previously exceeded timeout
        app.last_user_activity = Instant::now() - Duration::from_secs(35);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(780.0, 540.0))),
                time: Some(0.05),
                events: vec![egui::Event::PointerMoved(Pos2::new(100.0, 100.0))],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        assert!(!app.pin_auto_lock_sent, "real pointer move must reset idle timer");
        assert!(cmd_rx.try_recv().is_err());

        // Idle timeout without input dispatches UiCommand::LockNow and clears transient buffers
        app.show_emoji_picker = true;
        app.show_pin_modal = true;
        app.pin_setup_new = "12345".to_string();
        app.last_user_activity = Instant::now() - Duration::from_secs(31);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(780.0, 540.0))),
                time: Some(0.10),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        assert!(app.pin_auto_lock_sent);
        assert!(!app.show_emoji_picker);
        assert!(!app.show_pin_modal);
        assert!(app.pin_setup_new.is_empty());
        assert!(matches!(cmd_rx.try_recv(), Ok(UiCommand::LockNow)));

        // AI settings modal renders quick presets + non-spoofing note inside 640x480
        let ai_ctx = egui::Context::default();
        install_system_fonts(&ai_ctx, false, false);
        app.pin_state.enabled = false;
        app.show_ai_modal = true;
        let mut last_out = None;
        for frame in 0..3 {
            let out = ai_ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| app.render_ai_setup_modal(ctx),
            );
            last_out = Some(out);
        }
        let texts = collect_painted_texts(last_out.as_ref().expect("ai modal out"));
        assert!(texts.contains("OpenAI chính chủ"), "missing OpenAI preset: {texts}");
        assert!(texts.contains("OpenRouter"), "missing OpenRouter preset: {texts}");
        assert!(texts.contains("Gemini OpenAI"), "missing Gemini preset: {texts}");
        assert!(texts.contains("Ollama cục bộ"), "missing Ollama preset: {texts}");
        assert!(texts.contains("Hydrogen Medium (Mặc định)"), "missing Hydrogen preset: {texts}");
        assert!(texts.contains("Google Gemini (v1beta)"), "missing Gemini v1beta preset/option: {texts}");
        assert!(texts.contains("Áp dụng cấu hình dán"), "missing paste config button: {texts}");
        assert!(texts.contains("403 client_not_allowed"), "missing non-spoofing note: {texts}");
    }

    #[test]
    fn file_download_name_extraction_and_overlay_states_render_cleanly() {
        let msg = ChatMessage {
            msg_id: "m1".to_string(),
            cli_msg_id: String::new(),
            conv_id: "c1".to_string(),
            sender_id: "u1".to_string(),
            sender_name: "Tester".to_string(),
            content: "[Tệp] Báo cáo quý 4.pdf (1.2 MB)".to_string(),
            thumb_url: String::new(),
            file_url: "https://cdn.example/dl/abc123".to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_000_000,
            is_self: false,
            msg_type: "share.file".to_string(),
        };
        let suggested = build_suggested_attachment_name(&msg);
        assert_eq!(suggested, "Báo cáo quý 4.pdf");
        assert!(has_plausible_file_extension(&suggested));

        let generic = ChatMessage {
            content: "[Tệp]".to_string(),
            ..msg
        };
        assert_eq!(build_suggested_attachment_name(&generic), "");
        assert!(!has_plausible_file_extension(""));
        assert!(!has_plausible_file_extension("tailieu_khong_duoi"));

        let (mut app, _ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        app.file_download_status = Some(FileDownloadUiState::Completed {
            path: PathBuf::from(r"C:\Temp\Báo cáo quý 4.pdf"),
            filename: "Báo cáo quý 4.pdf".to_string(),
            bytes: 1200,
        });
        let mut last_out = None;
        for frame in 0..2 {
            last_out = Some(ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(780.0, 540.0))),
                    time: Some(frame as f64 * 0.05),
                    ..Default::default()
                },
                |ctx| app.render_file_download_overlay(ctx),
            ));
        }
        let texts = collect_painted_texts(last_out.as_ref().expect("overlay out"));
        assert!(texts.contains("Mở tệp"), "missing Mở tệp button: {texts}");
        assert!(texts.contains("Mở thư mục"), "missing Mở thư mục button: {texts}");
    }

    #[test]
    fn search_inputs_keep_focus_across_loading_and_debounce() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, _ev_tx, mut cmd_rx) = ZaloNativeApp::new_for_test();
        app.auth_phase = AuthPhase::Authenticated;
        app.conversations.push(test_conv("u1", "1", false));
        app.select_conversation("u1".to_string());
        while cmd_rx.try_recv().is_ok() {}

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(980.0, 640.0));
        let in_chat_id = egui::Id::new("lvz_in_chat_search_input");
        let global_id = egui::Id::new("lvz_global_search_input");
        let mut t = 0.05;

        // 1. Opening in-chat search focuses the search input once.
        app.open_chat_search();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(in_chat_id),
            "opening in-chat search must auto-focus input"
        );

        // 2. Typing 1 letter schedules debounce without firing immediate search or dropping focus.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events: vec![egui::Event::Text("a".to_string())],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(app.chat_search_query, "a");
        assert!(!app.chat_search_loading, "1st letter must be debounced");
        assert!(app.chat_search_debounce_at.is_some());
        assert_eq!(ctx.memory(|m| m.focused()), Some(in_chat_id));
        while let Ok(cmd) = cmd_rx.try_recv() {
            assert!(
                !matches!(cmd, UiCommand::SearchInConversation { .. }),
                "SearchInConversation must not fire before debounce expires: {cmd:?}"
            );
        }

        // 3. When debounce expires, search starts (spinner visible) and focus stays on input.
        app.chat_search_debounce_at = Some(Instant::now() - Duration::from_secs(1));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert!(app.chat_search_loading);
        assert!(app.chat_search_debounce_at.is_none());
        assert_eq!(ctx.memory(|m| m.focused()), Some(in_chat_id));
        let mut saw_in_chat = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let UiCommand::SearchInConversation { query, .. } = cmd {
                assert_eq!(query, "a");
                saw_in_chat = true;
            }
        }
        assert!(saw_in_chat, "expected debounced SearchInConversation");

        // 4. Typing while spinner is visible keeps focus and appends cleanly.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events: vec![egui::Event::Text("b".to_string())],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(app.chat_search_query, "ab");
        assert_eq!(ctx.memory(|m| m.focused()), Some(in_chat_id));

        // 5. Rendering results (▼, ▲, 1/2 counter before input) preserves focus on next keystroke.
        app.chat_search_loading = false;
        app.chat_search_hits = vec![
            test_msg("u1", "m1", "webchat", "abc hit 1", "", ""),
            test_msg("u1", "m2", "webchat", "abc hit 2", "", ""),
        ];
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events: vec![egui::Event::Text("c".to_string())],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(app.chat_search_query, "abc");
        assert_eq!(ctx.memory(|m| m.focused()), Some(in_chat_id));

        // 6. Global search modal auto-focuses, debounces 1st letter, and triggers immediately on Enter.
        app.open_global_search();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(global_id),
            "opening global search must auto-focus input"
        );

        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events: vec![egui::Event::Text("h".to_string())],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        t += 0.05;
        assert_eq!(app.global_search_query, "h");
        assert!(!app.global_search_loading, "global search must debounce 1st letter");
        assert!(app.global_search_debounce_at.is_some());
        assert_eq!(ctx.memory(|m| m.focused()), Some(global_id));

        while cmd_rx.try_recv().is_ok() {}
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| app.render_app_frame(ctx),
        );
        assert!(app.global_search_loading, "Enter must trigger global search immediately");
        assert!(app.global_search_debounce_at.is_none());
        assert_eq!(ctx.memory(|m| m.focused()), Some(global_id));
        let mut saw_global = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if let UiCommand::SearchGlobal { query, .. } = cmd {
                assert_eq!(query, "h");
                saw_global = true;
            }
        }
        assert!(saw_global, "expected immediate SearchGlobal on Enter");
    }

    #[test]
    fn notification_settings_modal_and_per_conv_mute_render_cleanly() {
        let ctx = egui::Context::default();
        install_system_fonts(&ctx, false, false);
        let (mut app, _ev_tx, _cmd_rx) = ZaloNativeApp::new_for_test();
        app.auth_phase = AuthPhase::Authenticated;
        app.conversations.push(test_conv("u1", "1", false));
        app.conversations.push(test_conv("g10", "10", true));
        app.selected_conv_id = Some("u1".to_string());
        app.notification_settings.enabled = true;
        app.notification_settings.toggle_conv_muted("g10");

        // 1. Per-conv mute, category toggles, active-focused mute, and show_preview redaction
        assert_eq!(
            app.resolve_notify_payload(
                NotificationCategory::GroupMessage,
                "g10",
                "Nhóm ồn".to_string(),
                "Spam".to_string(),
            ),
            None
        );
        assert_eq!(
            app.resolve_notify_payload(
                NotificationCategory::DirectMessage,
                "u1",
                "Alice".to_string(),
                "Hello".to_string(),
            ),
            Some(("Alice".to_string(), "Hello".to_string()))
        );
        app.notification_settings.show_preview = false;
        assert_eq!(
            app.resolve_notify_payload(
                NotificationCategory::DirectMessage,
                "u1",
                "Alice".to_string(),
                "Secret".to_string(),
            ),
            Some(("LVZ".to_string(), "Có tin nhắn mới".to_string()))
        );
        app.notification_settings.show_preview = true;
        app.notification_settings.group_messages = false;
        assert_eq!(
            app.resolve_notify_payload(
                NotificationCategory::GroupMessage,
                "g99",
                "Nhóm".to_string(),
                "Hi".to_string(),
            ),
            None
        );
        assert_eq!(
            app.resolve_notify_payload(
                NotificationCategory::IncomingCall,
                "g99",
                "Cuộc gọi Zalo đến".to_string(),
                "Ai đó đang gọi".to_string(),
            ),
            Some(("Cuộc gọi Zalo đến".to_string(), "Ai đó đang gọi".to_string()))
        );

        // 2. Tray actions respect PIN lock state
        app.pin_state.enabled = true;
        app.pin_state.locked = true;
        app.apply_tray_actions(&ctx, &[TrayAction::OpenNotificationSettings]);
        assert!(!app.show_notification_modal);

        app.pin_state.locked = false;
        app.apply_tray_actions(&ctx, &[TrayAction::OpenNotificationSettings]);
        assert!(app.show_notification_modal);

        app.apply_tray_actions(&ctx, &[TrayAction::ToggleNotifications]);
        assert!(!app.notification_settings.enabled);
        app.apply_tray_actions(&ctx, &[TrayAction::ToggleNotifications]);
        assert!(app.notification_settings.enabled);

        // 3. Modal renders within both 640x480 and 780x540 bounds cleanly
        for (w, h) in [(640.0_f32, 480.0_f32), (780.0_f32, 540.0_f32)] {
            let modal_ctx = egui::Context::default();
            install_system_fonts(&modal_ctx, false, false);
            let mut last_out = None;
            for frame in 0..3 {
                last_out = Some(modal_ctx.run(
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h))),
                        time: Some(frame as f64 * 0.05),
                        ..Default::default()
                    },
                    |ctx| app.render_notification_settings_modal(ctx),
                ));
            }
            let win_id = egui::Id::new("Cài đặt thông báo");
            let rect = modal_ctx
                .memory(|m| m.area_rect(win_id))
                .expect("notification modal area rect");
            assert!(
                rect.left() >= -1.0 && rect.right() <= w + 1.0 && rect.top() >= -1.0 && rect.bottom() <= h + 1.0,
                "notification modal exceeded {w}x{h}: {rect:?}"
            );
            let texts = collect_painted_texts(last_out.as_ref().expect("notify modal out"));
            assert!(texts.contains("Bật thông báo Windows"));
            assert!(texts.contains("Tin nhắn 1-1"));
            assert!(texts.contains("Tin nhắn nhóm"));
            assert!(texts.contains("Cuộc gọi đến"));
            assert!(texts.contains("Âm thanh thông báo"));
            assert!(texts.contains("Nhấp nháy biểu tượng Taskbar"));
            assert!(texts.contains("Hiển thị nội dung xem trước tin nhắn"));
            assert!(texts.contains("Thông báo theo từng hội thoại"));
        }
    }
}
