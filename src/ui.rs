//! Native GPU-accelerated 3-pane Zalo PC UI (`eframe` / `egui`).

use crate::config::ZALO_BUILD_PROVENANCE;
use crate::map_view::{
    extract_map_coords, google_maps_url, lat_lon_to_tile_xy, osm_tile_url, osm_web_url,
    parse_lat_lon_pair, tile_xy_to_lat_lon, MapCoords,
};
use crate::models::{
    AppEvent, AuthPhase, ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope,
    GroupMemberItem, PhoneLookupUser, PlaceHit, SearchHit, StickerItem, UiCommand, WsStatus,
};
use crate::protocol::{
    format_link_sidebar_preview, parse_sprite_meta, resize_media_rgba, spawn_worker, WorkerHandle,
};
use crate::ram_monitor::{sample_current_process_ram, RamStats};
use crate::storage::{compare_zalo_msg_id, sanitize_profile_name, Storage};
use crate::theme::{
    paint_linear_gradient, paint_prism_hairline, paint_rounded_gradient, paint_soft_shadow,
    paint_theme_preview, rounded_gradient_shapes, soft_shadow_shape, GradientAxis, ThemePreset,
    ThemeSpec,
};
use crate::win_emoji::{
    contains_cjk, contains_hangul, emoji_categories, emoji_only_count, extract_first_http_url,
    tokenize_rich_text, ColorEmojiRenderer, RichToken,
};
use crate::win_native::{
    copy_image_rgba_to_clipboard, pick_any_file, pick_photo_file, read_clipboard_image_png,
    save_image_png_dialog, WinNotifier,
};
use chrono::{Datelike, Local, TimeZone};
use egui::{
    Align, Color32, ColorImage, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Layout, Margin, Pos2, Rect, RichText, ScrollArea, Sense, Shape, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Vec2,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

const MAX_AVATAR_CACHE: usize = 150;
const MAX_MEDIA_CACHE: usize = 240;
const MAX_EMOJI_CACHE: usize = 512;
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
}

struct ForwardModalState {
    msg: ChatMessage,
    filter: String,
    selected_conv_ids: HashSet<String>,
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
    Bell(bool),
    Theme,
    Log,
    Logout,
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
    Error(String),
}

struct StagedPhoto {
    filename: String,
    bytes: Vec<u8>,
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
    thumb_url: String,
    file_url: String,
    title: String,
}

impl LightboxItem {
    fn best_url(&self) -> &str {
        if !self.file_url.is_empty() {
            &self.file_url
        } else {
            &self.thumb_url
        }
    }
}

struct ImageLightboxState {
    items: Vec<LightboxItem>,
    index: usize,
    loading: bool,
    error: Option<String>,
    full_tex: Option<(String, TextureHandle, Vec2, usize, usize, Vec<u8>)>,
    zoom: f32,
    pan: Vec2,
    status_note: Option<String>,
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

    let url = if m.file_url.starts_with("https://") || m.file_url.starts_with("http://") {
        m.file_url.trim().to_string()
    } else {
        extract_first_http_url(content_trim).unwrap_or_default()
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

fn save_recent_emojis(items: &[String]) {
    let dir = Storage::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(RECENT_EMOJIS_FILE), items.join("\n"));
}

pub struct ZaloNativeApp {
    worker: WorkerHandle,
    event_rx: mpsc::UnboundedReceiver<AppEvent>,
    picker_tx: std::sync::mpsc::Sender<PickerResult>,
    picker_rx: std::sync::mpsc::Receiver<PickerResult>,

    notifier: WinNotifier,
    notifications_enabled: bool,
    last_window_title: String,

    active_profile: Option<String>,
    show_accounts_modal: bool,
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
    messages_by_conv: HashMap<String, Vec<ChatMessage>>,
    history_loading_conv: Option<String>,
    history_notes: HashMap<String, String>,

    avatar_textures: HashMap<String, TextureHandle>,
    avatar_order: VecDeque<String>,
    media_textures: HashMap<String, (TextureHandle, Vec2)>,
    media_order: VecDeque<String>,
    requested_images: HashSet<String>,
    failed_images: HashSet<String>,
    failed_image_reasons: HashMap<String, String>,
    lvz_logo_frames: Vec<TextureHandle>,
    anim_start: Instant,

    font_state: FontStackState,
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
    show_chat_search: bool,
    chat_search_query: String,
    chat_search_kind: Option<ConvMediaKind>,
    chat_search_hits: Vec<ChatMessage>,
    chat_search_index: usize,
    chat_search_loading: bool,
    chat_search_req_id: u64,
    viewing_history_window_conv: Option<String>,
    jump_target_msg_id: Option<String>,
    highlighted_msg: Option<(String, Instant)>,

    show_global_search: bool,
    global_search_query: String,
    global_search_scope: GlobalSearchScope,
    global_search_convs: Vec<Conversation>,
    global_search_hits: Vec<SearchHit>,
    global_search_loading: bool,
    global_search_req_id: u64,
    phone_lookup_input: String,
    phone_lookup_loading: bool,
    phone_lookup_result: Option<PhoneLookupUser>,
    phone_lookup_error: Option<String>,

    show_info_panel: bool,
    info_tab: ConvInfoTab,
    conv_media_cache: HashMap<(String, ConvMediaKind), Vec<ChatMessage>>,
    conv_media_loading: HashSet<(String, ConvMediaKind)>,
    conv_media_notes: HashMap<(String, ConvMediaKind), String>,
    group_members_cache: HashMap<String, (usize, Vec<GroupMemberItem>)>,
    group_members_loading: HashSet<String>,
    group_members_error: HashMap<String, String>,
    group_member_filter: String,

    map_modal: Option<MapModalState>,
    forward_modal: Option<ForwardModalState>,
    toast: Option<(String, bool, Instant)>,

    lightbox: Option<ImageLightboxState>,
    scroll_to_bottom_once: bool,

    show_sticker_picker: bool,
    active_sticker_cate: i64,
    sticker_packs: HashMap<i64, Vec<StickerItem>>,
    sticker_packs_loading: HashSet<i64>,

    search_query: String,
    conv_filter: ConvFilter,
    draft_text: String,
    reply_target: Option<ChatMessage>,
    staged_photo: Option<StagedPhoto>,
    send_error: Option<String>,
    upload_status: Option<(String, String)>,
    last_typing_sent: Instant,
    seen_sent: HashSet<String>,

    theme: ThemePreset,
    show_theme_modal: bool,
    show_logs: bool,
    logs: Vec<String>,

    ram: RamStats,
    last_ram_sample: Instant,
}

impl ZaloNativeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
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

        let active_profile = Storage::active_profile();
        let next_profile = Storage::next_profile_name();
        let app = Self {
            worker,
            event_rx,
            picker_tx,
            picker_rx,
            notifier: WinNotifier::new(),
            notifications_enabled: true,
            last_window_title: String::new(),
            active_profile,
            show_accounts_modal: false,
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
            history_loading_conv: None,
            history_notes: HashMap::new(),
            avatar_textures: HashMap::new(),
            avatar_order: VecDeque::new(),
            media_textures: HashMap::new(),
            media_order: VecDeque::new(),
            requested_images: HashSet::new(),
            failed_images: HashSet::new(),
            failed_image_reasons: HashMap::new(),
            lvz_logo_frames,
            anim_start: Instant::now(),
            font_state,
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
            show_chat_search: false,
            chat_search_query: String::new(),
            chat_search_kind: None,
            chat_search_hits: Vec::new(),
            chat_search_index: 0,
            chat_search_loading: false,
            chat_search_req_id: 0,
            viewing_history_window_conv: None,
            jump_target_msg_id: None,
            highlighted_msg: None,
            show_global_search: false,
            global_search_query: String::new(),
            global_search_scope: GlobalSearchScope::All,
            global_search_convs: Vec::new(),
            global_search_hits: Vec::new(),
            global_search_loading: false,
            global_search_req_id: 0,
            phone_lookup_input: String::new(),
            phone_lookup_loading: false,
            phone_lookup_result: None,
            phone_lookup_error: None,
            show_info_panel: false,
            info_tab: ConvInfoTab::PhotoVideo,
            conv_media_cache: HashMap::new(),
            conv_media_loading: HashSet::new(),
            conv_media_notes: HashMap::new(),
            group_members_cache: HashMap::new(),
            group_members_loading: HashSet::new(),
            group_members_error: HashMap::new(),
            group_member_filter: String::new(),
            map_modal: None,
            forward_modal: None,
            toast: None,
            lightbox: None,
            scroll_to_bottom_once: false,
            show_sticker_picker: false,
            active_sticker_cate: 10130,
            sticker_packs: HashMap::new(),
            sticker_packs_loading: HashSet::new(),
            search_query: String::new(),
            conv_filter: ConvFilter::All,
            draft_text: String::new(),
            reply_target: None,
            staged_photo: None,
            send_error: None,
            upload_status: None,
            last_typing_sent: Instant::now() - std::time::Duration::from_secs(10),
            seen_sent: HashSet::new(),
            theme: ThemePreset::load_saved(),
            show_theme_modal: false,
            show_logs: false,
            logs: Vec::new(),
            ram: sample_current_process_ram(),
            last_ram_sample: Instant::now(),
        };
        app.apply_theme(&cc.egui_ctx);
        app
    }

    fn set_theme(&mut self, ctx: &egui::Context, preset: ThemePreset) {
        self.theme = preset;
        preset.save();
        self.apply_theme(ctx);
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        ctx.set_visuals(build_theme_visuals(self.theme.spec()));
    }

    fn request_image_once(&mut self, url: &str, is_avatar: bool) {
        let clean = url.trim();
        if clean.is_empty() || self.failed_images.contains(clean) {
            return;
        }
        let already = if is_avatar {
            self.avatar_textures.contains_key(clean)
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
            if raw.starts_with("https://") || raw.starts_with("http://") {
                self.failed_images.remove(raw);
                self.failed_image_reasons.remove(raw);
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
        let list = self.messages_by_conv.entry(msg.conv_id.clone()).or_default();
        if !msg.msg_id.starts_with("local-") && !msg.cli_msg_id.is_empty() {
            list.retain(|m| !(m.msg_id.starts_with("local-") && m.cli_msg_id == msg.cli_msg_id));
        }
        let exists = list.iter().any(|m| {
            m.msg_id == msg.msg_id
                || (!msg.cli_msg_id.is_empty() && m.cli_msg_id == msg.cli_msg_id)
        });
        if exists {
            return false;
        }
        list.push(msg);
        list.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| compare_zalo_msg_id(&a.msg_id, &b.msg_id))
        });
        true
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
                PickerResult::Error(e) => {
                    self.send_error = Some(e);
                }
            }
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                AppEvent::Log(line) => {
                    self.logs.push(line);
                    if self.logs.len() > 300 {
                        let excess = self.logs.len() - 300;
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
                    if !updated.avatar_url.is_empty() {
                        self.request_image_once(&updated.avatar_url, true);
                    }
                }
                AppEvent::MessagesLoaded { conv_id, messages } => {
                    if self.viewing_history_window_conv.as_deref() != Some(conv_id.as_str()) {
                        self.messages_by_conv.insert(conv_id, messages);
                    }
                }
                AppEvent::HistoryLoadDone { conv_id, added: _, note } => {
                    if self.history_loading_conv.as_deref() == Some(conv_id.as_str()) {
                        self.history_loading_conv = None;
                    }
                    self.history_notes.insert(conv_id, note);
                }
                AppEvent::IncomingMessage(msg) => {
                    let conv_id = msg.conv_id.clone();
                    let is_selected = self.selected_conv_id.as_deref() == Some(conv_id.as_str());
                    let is_self = msg.is_self;
                    let msg_id = msg.msg_id.clone();
                    let cli_msg_id = msg.cli_msg_id.clone();
                    let sender_id = msg.sender_id.clone();
                    let msg_type = msg.msg_type.clone();
                    self.bump_conversation_with_msg(&msg, !is_selected && !is_self);
                    self.upsert_conv_message(msg);
                    if is_selected {
                        let _ = self.worker.tx.send(UiCommand::MarkRead {
                            conv_id: conv_id.clone(),
                        });
                        if !is_self && self.seen_sent.insert(msg_id.clone()) {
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
                    if self.upload_status.as_ref().is_some_and(|(cid, _)| cid == &msg.conv_id) {
                        self.upload_status = None;
                    }
                    self.bump_conversation_with_msg(&msg, false);
                    self.upsert_conv_message(msg);
                }
                AppEvent::MessageUpdated(updated) => {
                    if let Some(list) = self.messages_by_conv.get_mut(&updated.conv_id) {
                        if let Some(slot) = list
                            .iter_mut()
                            .find(|m| m.msg_id == updated.msg_id || (!updated.cli_msg_id.is_empty() && m.cli_msg_id == updated.cli_msg_id))
                        {
                            *slot = updated;
                        }
                    }
                }
                AppEvent::NotifyUser { title, body } => {
                    if self.notifications_enabled {
                        self.notifier.notify(&title, &body, true);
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
                    let color_img = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    self.failed_images.remove(&url);
                    self.failed_image_reasons.remove(&url);
                    if is_avatar {
                        let tex = ctx.load_texture(
                            format!("avt:{url}"),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        self.avatar_textures.insert(url.clone(), tex);
                        self.avatar_order.push_back(url);
                        while self.avatar_order.len() > MAX_AVATAR_CACHE {
                            if let Some(old) = self.avatar_order.pop_front() {
                                self.avatar_textures.remove(&old);
                                self.requested_images.remove(&format!("a:{old}"));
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
                    self.failed_image_reasons.insert(url.clone(), reason);
                    self.failed_images.insert(url);
                }
                AppEvent::FullImageReady {
                    url,
                    width,
                    height,
                    rgba,
                } => {
                    if let Some(lb) = &mut self.lightbox {
                        let expected = lb
                            .items
                            .get(lb.index)
                            .map(|it| it.best_url().to_string())
                            .unwrap_or_default();
                        if expected == url {
                            let color_img =
                                ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                            let tex = ctx.load_texture(
                                format!("lb:{url}"),
                                color_img,
                                TextureOptions::LINEAR,
                            );
                            let sz = Vec2::new(width as f32, height as f32);
                            lb.full_tex = Some((url, tex, sz, width, height, rgba));
                            lb.loading = false;
                            lb.error = None;
                        }
                    }
                }
                AppEvent::FullImageFailed { url, error } => {
                    if let Some(lb) = &mut self.lightbox {
                        let expected = lb
                            .items
                            .get(lb.index)
                            .map(|it| it.best_url().to_string())
                            .unwrap_or_default();
                        if expected == url {
                            lb.loading = false;
                            lb.error = Some(error);
                        }
                    }
                }
                AppEvent::StickerPackLoaded { cate_id, items } => {
                    self.sticker_packs_loading.remove(&cate_id);
                    for item in items.iter().take(36) {
                        self.request_image_once(&item.preview_url, false);
                    }
                    self.sticker_packs.insert(cate_id, items);
                }
                AppEvent::StickerPackFailed { cate_id, error: _ } => {
                    self.sticker_packs_loading.remove(&cate_id);
                }
                AppEvent::InChatSearchResults {
                    req_id: _,
                    conv_id,
                    query,
                    hits,
                } => {
                    if self.selected_conv_id.as_deref() == Some(conv_id.as_str())
                        && query == self.chat_search_query.trim()
                    {
                        self.chat_search_loading = false;
                        for hit in hits.iter().take(24) {
                            if is_visual_media_msg(hit) {
                                let thumb = best_preview_thumb_url(hit, &self.failed_images).to_string();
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
                    req_id: _,
                    query,
                    convs,
                    hits,
                } => {
                    if query == self.global_search_query.trim() {
                        self.global_search_loading = false;
                        for hit in hits.iter().take(24) {
                            if is_visual_media_msg(&hit.msg) {
                                let thumb = best_preview_thumb_url(&hit.msg, &self.failed_images).to_string();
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
                    req_id: _,
                    conv_id,
                    messages,
                    target_msg_id,
                } => {
                    self.messages_by_conv.insert(conv_id.clone(), messages);
                    self.jump_target_msg_id = Some(target_msg_id.clone());
                    self.highlighted_msg = Some((target_msg_id, Instant::now()));
                    self.scroll_to_bottom_once = false;
                    self.viewing_history_window_conv = Some(conv_id);
                }
                AppEvent::ConversationMediaLoaded {
                    conv_id,
                    kind,
                    items,
                    total_in_conv,
                    remote_syncing: _,
                } => {
                    self.conv_media_loading.remove(&(conv_id.clone(), kind));
                    if kind == ConvMediaKind::PhotoVideo {
                        for it in items.iter().take(36) {
                            let thumb = best_preview_thumb_url(it, &self.failed_images).to_string();
                            if !thumb.is_empty() {
                                self.request_image_once(&thumb, false);
                            }
                        }
                    }
                    let shown = items.len();
                    self.conv_media_cache.insert((conv_id.clone(), kind), items);
                    if shown > 0 && total_in_conv > 0 {
                        let note = if shown >= 400 {
                            format!("Hiển thị {shown} mục mới nhất (trong {total_in_conv} tin nhắn)")
                        } else {
                            format!("{shown} mục cục bộ (trong {total_in_conv} tin nhắn)")
                        };
                        self.conv_media_notes.insert((conv_id, kind), note);
                    } else {
                        self.conv_media_notes.remove(&(conv_id, kind));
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
                        self.group_members_cache
                            .insert(conv_id, (total_members, members));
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
                    req_id: _,
                    query: _,
                    places,
                } => {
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
                AppEvent::MessageRemoved { conv_id, msg_id } => {
                    let matches_id = |m: &ChatMessage| !msg_id.is_empty() && m.msg_id == msg_id;
                    if let Some(list) = self.messages_by_conv.get_mut(&conv_id) {
                        list.retain(|m| !matches_id(m));
                    }
                    self.chat_search_hits.retain(|m| !matches_id(m));
                    for ((cid, _), items) in &mut self.conv_media_cache {
                        if cid == &conv_id {
                            items.retain(|m| !matches_id(m));
                        }
                    }
                }
                AppEvent::ToastNotice { message, is_error } => {
                    self.toast = Some((message, is_error, Instant::now()));
                }
                AppEvent::WsStatusChanged(st) => {
                    self.ws_status = st;
                }
                AppEvent::LoggedOut => {
                    self.conversations.clear();
                    self.messages_by_conv.clear();
                    self.selected_conv_id = None;
                    self.logged_uid.clear();
                    self.logged_name.clear();
                    self.self_avatar_url.clear();
                    self.sync_status.clear();
                    self.mobile_sync_active = false;
                    self.mobile_sync_banner.clear();
                    self.reply_target = None;
                    self.staged_photo = None;
                    self.show_sticker_picker = false;
                    self.sticker_packs.clear();
                    self.sticker_packs_loading.clear();
                    self.failed_images.clear();
                    self.failed_image_reasons.clear();
                    self.history_loading_conv = None;
                    self.history_notes.clear();
                    self.lightbox = None;
                    self.open_reaction_menu_id = None;
                    self.show_emoji_picker = false;
                    self.show_chat_search = false;
                    self.chat_search_query.clear();
                    self.chat_search_kind = None;
                    self.chat_search_hits.clear();
                    self.chat_search_index = 0;
                    self.chat_search_loading = false;
                    self.viewing_history_window_conv = None;
                    self.jump_target_msg_id = None;
                    self.highlighted_msg = None;
                    self.show_global_search = false;
                    self.global_search_query.clear();
                    self.global_search_convs.clear();
                    self.global_search_hits.clear();
                    self.global_search_loading = false;
                    self.phone_lookup_input.clear();
                    self.phone_lookup_loading = false;
                    self.phone_lookup_result = None;
                    self.phone_lookup_error = None;
                    self.show_info_panel = false;
                    self.conv_media_cache.clear();
                    self.conv_media_loading.clear();
                    self.conv_media_notes.clear();
                    self.group_members_cache.clear();
                    self.group_members_loading.clear();
                    self.group_members_error.clear();
                    self.group_member_filter.clear();
                    self.map_modal = None;
                    self.forward_modal = None;
                    self.toast = None;
                    self.expanded_links.clear();
                }
            }
        }

        let total_unread: i32 = self.conversations.iter().map(|c| c.unread_count.max(0)).sum();
        let base_title = match &self.active_profile {
            Some(p) => format!("LVZ [{p}]"),
            None => "LVZ".to_string(),
        };
        let with_name = if !self.logged_name.is_empty() && self.auth_phase == AuthPhase::Authenticated {
            format!("{base_title} — {}", self.logged_name)
        } else {
            base_title
        };
        let title = if total_unread > 0 {
            format!("({total_unread}) {with_name}")
        } else {
            with_name
        };
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    fn bump_conversation_with_msg(&mut self, msg: &ChatMessage, inc_unread: bool) {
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

    fn select_conversation(&mut self, conv_id: String) {
        self.selected_conv_id = Some(conv_id.clone());
        self.send_error = None;
        self.reply_target = None;
        self.open_reaction_menu_id = None;
        self.open_more_menu_id = None;
        self.show_chat_search = false;
        self.chat_search_query.clear();
        self.chat_search_kind = None;
        self.chat_search_hits.clear();
        self.chat_search_index = 0;
        self.chat_search_loading = false;
        self.viewing_history_window_conv = None;
        self.jump_target_msg_id = None;
        self.highlighted_msg = None;
        self.lightbox = None;
        self.scroll_to_bottom_once = true;
        let mut selected_conv = None;
        if let Some(c) = self.conversations.iter_mut().find(|c| c.id == conv_id) {
            c.unread_count = 0;
            selected_conv = Some(c.clone());
        }
        if let Some(conv) = selected_conv {
            let _ = self.worker.tx.send(UiCommand::LoadConversationHistory {
                conv_id: conv_id.clone(),
                peer_id: conv.peer_id.clone(),
                is_group: conv.is_group,
            });
            if self.show_info_panel {
                self.load_active_info_tab(&conv, false);
            }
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
            if let Some(cached) = self.conv_media_cache.get(&(conv.id.clone(), ConvMediaKind::PhotoVideo)) {
                for it in cached {
                    for u in [it.thumb_url.trim(), it.file_url.trim()] {
                        if !u.is_empty() {
                            self.failed_images.remove(u);
                            self.failed_image_reasons.remove(u);
                            self.requested_images.remove(&format!("m:{u}"));
                        }
                    }
                }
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
            self.selected_conv_id = Some(conv_id.clone());
            self.send_error = None;
            self.reply_target = None;
            self.open_reaction_menu_id = None;
            self.open_more_menu_id = None;
            self.lightbox = None;
            if let Some(c) = self.conversations.iter_mut().find(|c| c.id == conv_id) {
                c.unread_count = 0;
            }
        }
        self.jump_target_msg_id = Some(msg_id.clone());
        self.highlighted_msg = Some((msg_id.clone(), Instant::now()));
        self.viewing_history_window_conv = Some(conv_id.clone());
        self.scroll_to_bottom_once = false;
        let _ = self.worker.tx.send(UiCommand::LoadMessagesAround {
            req_id: 0,
            conv_id,
            target_msg_id: msg_id,
            target_ts: timestamp_ms,
        });
    }

    fn open_map_viewer(&mut self, coords: MapCoords) {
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
        });
    }

    fn open_map_picker(&mut self, conv: &Conversation) {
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
        });
    }

    fn submit_draft(&mut self) {
        let Some(conv_id) = self.selected_conv_id.clone() else {
            return;
        };
        let Some(conv) = self.conversations.iter().find(|c| c.id == conv_id).cloned() else {
            return;
        };

        if let Some(staged) = self.staged_photo.take() {
            let caption = self.draft_text.trim().to_string();
            let _ = self.worker.tx.send(UiCommand::SendPhotoBytes {
                conv_id: conv.id,
                peer_id: conv.peer_id,
                is_group: conv.is_group,
                filename: staged.filename,
                bytes: staged.bytes,
                width: staged.width,
                height: staged.height,
                caption,
            });
            self.draft_text.clear();
            return;
        }

        let text = self.draft_text.trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(target) = self.reply_target.take() {
            let _ = self.worker.tx.send(UiCommand::SendQuote {
                conv_id: conv.id,
                peer_id: conv.peer_id,
                is_group: conv.is_group,
                text,
                target: Box::new(target),
            });
        } else {
            let _ = self.worker.tx.send(UiCommand::SendMessage {
                conv_id: conv.id,
                peer_id: conv.peer_id,
                is_group: conv.is_group,
                text,
            });
        }
        self.draft_text.clear();
    }

    fn try_stage_clipboard_image(&mut self, ctx: &egui::Context) -> bool {
        let Some((png_bytes, w, h)) = read_clipboard_image_png() else {
            return false;
        };
        if let Ok(dyn_img) = image::load_from_memory(&png_bytes) {
            let (pw, ph, rgba) = resize_media_rgba(dyn_img, 180);
            let color_img = ColorImage::from_rgba_unmultiplied([pw, ph], &rgba);
            let tex = ctx.load_texture("staged-clip", color_img, TextureOptions::LINEAR);
            self.staged_photo = Some(StagedPhoto {
                filename: "clipboard.png".to_string(),
                bytes: png_bytes,
                width: w,
                height: h,
                preview_tex: tex,
            });
            return true;
        }
        false
    }

    fn trigger_photo_picker(&self, ctx: &egui::Context, conv: &Conversation) {
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        let cid = conv.id.clone();
        let pid = conv.peer_id.clone();
        let is_group = conv.is_group;
        std::thread::spawn(move || {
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
        let tx = self.picker_tx.clone();
        let ctx_clone = ctx.clone();
        let cid = conv.id.clone();
        let pid = conv.peer_id.clone();
        let is_group = conv.is_group;
        std::thread::spawn(move || {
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
                        ui.horizontal(|ui| {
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
                                            self.ram.private_mb, self.ram.working_set_mb
                                        ))
                                        .size(11.5)
                                        .strong()
                                        .color(t.online_dot),
                                    );
                                });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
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
                                }
                            });
                        });
                    });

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
                                    AuthPhase::Expired(reason)
                                    | AuthPhase::Error(reason)
                                    | AuthPhase::OfflineRetry(reason) => {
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
            let frame_idx = ((self.anim_start.elapsed().as_millis() / 180) as usize)
                % self.lvz_logo_frames.len();
            let tex = &self.lvz_logo_frames[frame_idx];
            ui.painter().image(
                tex.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            );
            if ctx.input(|i| i.focused) {
                ctx.request_repaint_after(std::time::Duration::from_millis(240));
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

    fn render_main_chat(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();

        if !self.self_avatar_url.is_empty() {
            let avt = self.self_avatar_url.clone();
            self.request_image_once(&avt, true);
        }

        // 1. Left Navigation Rail
        egui::SidePanel::left("zalo-nav-rail")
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
                Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin::symmetric(8, 12))
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            self.render_lvz_pixel_logo(ctx, ui, 40.0)
                                .on_hover_text("LVZ — Zalo Native Core");
                            ui.add_space(2.0);
                            ui.label(RichText::new("LVZ").size(10.0).strong().color(t.rail_icon_fg));
                            ui.add_space(10.0);

                            let resp = self.render_avatar(
                                ui,
                                &self.self_avatar_url,
                                &self.logged_name,
                                false,
                                42.0,
                                true,
                            );
                            resp.on_hover_text(format!("{} (UID: {})", self.logged_name, self.logged_uid));

                            ui.add_space(18.0);

                            if paint_rail_icon_btn(
                                ui,
                                RailIcon::Search,
                                "Tìm kiếm toàn bộ & tra SĐT (Ctrl+K)",
                                self.show_global_search,
                                &t,
                            ) {
                                self.show_global_search = !self.show_global_search;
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
                            }

                            ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                                if paint_rail_icon_btn(ui, RailIcon::Logout, "Đăng xuất", false, &t) {
                                    let _ = self.worker.tx.send(UiCommand::Logout);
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
                                    RailIcon::Theme,
                                    &format!("Giao diện: {} (Ctrl+Shift+T để đổi nhanh)", self.theme.display_name()),
                                    self.show_theme_modal,
                                    &t,
                                ) {
                                    self.show_theme_modal = !self.show_theme_modal;
                                }
                                ui.add_space(8.0);
                                if paint_rail_icon_btn(
                                    ui,
                                    RailIcon::Bell(self.notifications_enabled),
                                    if self.notifications_enabled {
                                        "Thông báo Windows: ĐANG BẬT (bấm để tắt)"
                                    } else {
                                        "Thông báo Windows: ĐANG TẮT (bấm để bật)"
                                    },
                                    self.notifications_enabled,
                                    &t,
                                ) {
                                    self.notifications_enabled = !self.notifications_enabled;
                                }
                                ui.add_space(8.0);
                                if paint_rail_icon_btn(
                                    ui,
                                    RailIcon::Sync,
                                    "Đồng bộ hồ sơ, Cloud, ghim & tin nhắn gần đây",
                                    false,
                                    &t,
                                ) {
                                    let _ = self.worker.tx.send(UiCommand::RefreshConversations);
                                }
                            });
                        });
                    });
            });

        // 2. Middle Conversation List Pane
        let ConvListRenderOutput {
            panel_rect: _,
            to_fetch_avatars,
            clicked_conv,
            open_global_search,
            toggle_pin,
            toggle_unread,
            open_info,
        } = render_conv_list_side_panel(
            ctx,
            &mut self.search_query,
            &mut self.conv_filter,
            &self.conversations,
            self.selected_conv_id.as_deref(),
            &self.avatar_textures,
            &self.failed_images,
            t,
        );

        for u in to_fetch_avatars {
            self.request_image_once(&u, true);
        }
        if open_global_search {
            self.show_global_search = true;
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
        let mut open_map_target: Option<MapCoords> = None;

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

                let selected = self
                    .selected_conv_id
                    .as_ref()
                    .and_then(|id| self.conversations.iter().find(|c| &c.id == id))
                    .cloned();

                // Header bar
                let header_actions = render_chat_header_bar(
                    ui,
                    selected.as_ref(),
                    &self.avatar_textures,
                    self.ram.private_mb,
                    &self.ws_status,
                    &self.sync_status,
                    self.show_chat_search,
                    self.show_info_panel,
                    t,
                );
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
                    self.notifier.notify(
                        "LVZ — Thông báo",
                        "Thông báo Windows + âm báo đang hoạt động bình thường!",
                        true,
                    );
                }
                if header_actions.toggle_search {
                    self.show_chat_search = !self.show_chat_search;
                    if !self.show_chat_search {
                        self.chat_search_query.clear();
                        self.chat_search_kind = None;
                        self.chat_search_hits.clear();
                        self.chat_search_index = 0;
                        self.chat_search_loading = false;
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

                if !self.mobile_sync_banner.is_empty() {
                    let mut dismiss_banner = false;
                    let mut cancel_mobile = false;
                    let banner_kind =
                        classify_mobile_sync_banner(self.mobile_sync_active, &self.mobile_sync_banner);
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
                                    ui.horizontal(|ui| {
                                        if self.mobile_sync_active {
                                            ui.spinner();
                                        }
                                        ui.label(
                                            RichText::new(&self.mobile_sync_banner)
                                                .size(12.0)
                                                .color(t.text_primary),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if self.mobile_sync_active {
                                                if paint_pill_button(
                                                    ui,
                                                    "Hủy",
                                                    false,
                                                    CornerRadius::same(9),
                                                    &t,
                                                )
                                                .clicked()
                                                {
                                                    cancel_mobile = true;
                                                }
                                            } else if paint_pill_button(
                                                ui,
                                                "Đóng",
                                                false,
                                                CornerRadius::same(9),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                dismiss_banner = true;
                                            }
                                        });
                                    });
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
                    if cancel_mobile {
                        let _ = self.worker.tx.send(UiCommand::CancelMobileSync);
                    }
                    if dismiss_banner {
                        self.mobile_sync_banner.clear();
                    }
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

                let search_match_count = self.chat_search_hits.len();
                let search_list_h = if self.show_chat_search && search_match_count > 0 {
                    if self.chat_search_kind == Some(ConvMediaKind::PhotoVideo) {
                        236.0
                    } else {
                        132.0
                    }
                } else {
                    0.0
                };
                let extra_draft_lines =
                    self.draft_text.lines().count().saturating_sub(2).min(4) as f32;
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
                    let wrap_extra = if ui.available_width() < 360.0 { 28.0 } else { 0.0 };
                    82.0 + wrap_extra + search_list_h
                } else {
                    0.0
                };
                let hist_banner_h = if self.viewing_history_window_conv.as_deref() == Some(conv.id.as_str()) {
                    40.0
                } else {
                    0.0
                };
                let composer_height = 128.0 + extra_composer_h;
                let avail_h =
                    (ui.available_height() - composer_height - search_bar_h - hist_banner_h).max(120.0);

                let msgs = self
                    .messages_by_conv
                    .get(&conv.id)
                    .cloned()
                    .unwrap_or_default();
                self.ensure_unicode_fonts_for_ui(ctx, &msgs);

                if self.viewing_history_window_conv.as_deref() == Some(conv.id.as_str()) {
                    let mut jump_latest = false;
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
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new("Đang xem ngữ cảnh lịch sử cũ (đã tải quanh kết quả tìm kiếm)")
                                                .size(12.0)
                                                .color(t.text_primary),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if paint_pill_button(
                                                ui,
                                                "Về tin nhắn mới nhất",
                                                true,
                                                CornerRadius::same(9),
                                                &t,
                                            )
                                            .clicked()
                                            {
                                                jump_latest = true;
                                            }
                                        });
                                    });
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
                    if jump_latest {
                        self.viewing_history_window_conv = None;
                        self.jump_target_msg_id = None;
                        self.scroll_to_bottom_once = true;
                        let _ = self.worker.tx.send(UiCommand::LoadLatestMessages {
                            conv_id: conv.id.clone(),
                        });
                    }
                }

                if self.show_chat_search {
                    let mut trigger_search = false;
                    let mut step_delta: Option<isize> = None;
                    let mut jump_hit: Option<(usize, ChatMessage)> = None;
                    let mut open_search_lightbox: Option<(String, String)> = None;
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
                                                                .frame(false)
                                                                .hint_text("Tìm trong hội thoại...")
                                                                .desired_width(
                                                                    (pill_w - 22.0).max(52.0),
                                                                );
                                                            let resp = ui.add(search_te);
                                                            if resp.changed()
                                                                || (resp.has_focus()
                                                                    && ctx.input(|i| {
                                                                        i.key_pressed(
                                                                            egui::Key::Enter,
                                                                        )
                                                                    }))
                                                            {
                                                                trigger_search = true;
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
                                            trigger_search = true;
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
                                                                        hit.msg_type.contains("video"),
                                                                    ));
                                                                } else if ev.open_preview {
                                                                    self.chat_search_index = idx;
                                                                    if hit.msg_type.contains("video") {
                                                                        let u = if !hit.file_url.is_empty() {
                                                                            &hit.file_url
                                                                        } else {
                                                                            &hit.thumb_url
                                                                        };
                                                                        if u.starts_with("http") {
                                                                            let _ = webbrowser::open(u);
                                                                        }
                                                                    } else {
                                                                        open_search_lightbox = Some((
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
                                                                    let has_thumb = !best_preview_thumb_url(hit, &self.failed_images).is_empty();
                                                                    if hit.msg_type.contains("video") {
                                                                        let u = if !hit.file_url.is_empty() {
                                                                            &hit.file_url
                                                                        } else {
                                                                            &hit.thumb_url
                                                                        };
                                                                        if u.starts_with("http") {
                                                                            let _ = webbrowser::open(u);
                                                                        }
                                                                    } else if !has_thumb && item_failure_reason(hit, &self.failed_image_reasons).is_some() {
                                                                        retry_media_items.push((
                                                                            hit.thumb_url.clone(),
                                                                            hit.file_url.clone(),
                                                                            false,
                                                                        ));
                                                                    } else {
                                                                        open_search_lightbox = Some((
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
                        self.show_chat_search = false;
                        self.chat_search_query.clear();
                        self.chat_search_kind = None;
                        self.chat_search_hits.clear();
                        self.chat_search_index = 0;
                        self.chat_search_loading = false;
                    } else {
                        if open_gallery_panel {
                            self.show_info_panel = true;
                            self.info_tab = ConvInfoTab::PhotoVideo;
                            self.request_conv_media(&conv, ConvMediaKind::PhotoVideo, false);
                        }
                        if let Some((thumb_u, file_u)) = open_search_lightbox {
                            let items = self.chat_search_hits.clone();
                            self.open_image_lightbox(&items, &thumb_u, &file_u);
                        }
                        if trigger_search {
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

                let is_hist_loading = self.history_loading_conv.as_deref() == Some(conv.id.as_str());
                let hist_note = self.history_notes.get(&conv.id).cloned();
                let mut trigger_older_history = false;
                let mut trigger_full_resync = false;
                let mut trigger_mobile_sync = false;
                let mut open_lightbox_target: Option<(String, String)> = None;

                let msg_scroll = ScrollArea::vertical()
                    .id_salt(("msg-scroll", &conv.id))
                    .max_height(avail_h)
                    .stick_to_bottom(
                        self.viewing_history_window_conv.is_none()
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
                            best_preview_thumb_url(m, &self.failed_images).to_string()
                        } else if !m.thumb_url.is_empty()
                            && !self.failed_images.contains(&m.thumb_url)
                        {
                            m.thumb_url.clone()
                        } else {
                            String::new()
                        };
                        if !fetch_u.is_empty() && !self.media_textures.contains_key(&fetch_u) {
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
                            &mut open_lightbox_target,
                            &mut open_map_target,
                            &mut to_fetch_media,
                            &mut retry_media_items,
                        );
                        if self.jump_target_msg_id.as_deref() == Some(m.msg_id.as_str()) {
                            ui.scroll_to_rect(bubble_rect, Some(Align::Center));
                            self.jump_target_msg_id = None;
                        }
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

                if let Some((thumb_u, file_u)) = open_lightbox_target {
                    self.open_image_lightbox(&msgs, &thumb_u, &file_u);
                }
                if let Some(coords) = open_map_target {
                    self.open_map_viewer(coords);
                }

                if trigger_older_history {
                    let oldest_msg_id = msgs
                        .iter()
                        .find(|m| !m.msg_id.is_empty() && m.msg_id.chars().all(|c| c.is_ascii_digit()) && m.msg_id != "0")
                        .map(|m| m.msg_id.clone())
                        .unwrap_or_default();
                    self.history_loading_conv = Some(conv.id.clone());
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
                                            self.scroll_to_bottom_once = true;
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
                                                    && !self.try_stage_clipboard_image(ctx)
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
                                                    } else if let Some(list) = items {
                                                        if list.is_empty() {
                                                            ui.label(RichText::new("Không có sticker trong bộ này").size(12.0).color(t.text_muted));
                                                        } else {
                                                            ui.horizontal_wrapped(|ui| {
                                                                for item in list.iter().take(36) {
                                                                    if !self.media_textures.contains_key(&item.preview_url)
                                                                        && !self.failed_images.contains(&item.preview_url)
                                                                    {
                                                                        to_fetch_media.push(item.preview_url.clone());
                                                                    }
                                                                    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::click());
                                                                    if resp.hovered() {
                                                                        ui.painter().rect_filled(
                                                                            rect,
                                                                            CornerRadius::same(t.widget_radius),
                                                                            t.sidebar_item_hover,
                                                                        );
                                                                    }
                                                                    if let Some((tex, _)) = self.media_textures.get(&item.preview_url) {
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
                                                    }
                                                });
                                        });

                                    if let Some(cid) = switch_cate {
                                        self.active_sticker_cate = cid;
                                        if !self.sticker_packs.contains_key(&cid)
                                            && !self.sticker_packs_loading.contains(&cid)
                                        {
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
                                    Frame::new()
                                        .fill(t.input_bg)
                                        .stroke(Stroke::new(1.0_f32, t.border))
                                        .corner_radius(CornerRadius::same(t.widget_radius))
                                        .inner_margin(Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.image((staged.preview_tex.id(), Vec2::splat(56.0)));
                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "{} ({}×{})",
                                                            staged.filename, staged.width, staged.height
                                                        ))
                                                        .size(12.0)
                                                        .strong(),
                                                    );
                                                    ui.label(
                                                        RichText::new("Nhập chú thích (tùy chọn) rồi nhấn Enter/Gửi")
                                                            .size(11.0)
                                                            .color(t.text_muted),
                                                    );
                                                });
                                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                    if paint_pill_button(
                                                        ui,
                                                        "Xóa",
                                                        false,
                                                        CornerRadius::same(8),
                                                        &t,
                                                    )
                                                    .clicked()
                                                    {
                                                        clear_staged = true;
                                                    }
                                                });
                                            });
                                        });
                                }
                                if clear_staged {
                                    self.staged_photo = None;
                                }

                                ui.add_space(7.0);
                                ui.horizontal(|ui| {
                                    let input_w = (ui.available_width() - 90.0).max(120.0);
                                    let draft_id = egui::Id::new(("draft-input", &conv.id));
                                    let enter_pressed = ctx.memory(|m| m.focused() == Some(draft_id))
                                        && ctx.input_mut(|i| {
                                            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                                        });
                                    if enter_pressed {
                                        while self.draft_text.ends_with('\n') || self.draft_text.ends_with('\r') {
                                            self.draft_text.pop();
                                        }
                                        self.submit_draft();
                                    }

                                    let is_focused = ctx.memory(|m| m.focused() == Some(draft_id));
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

                                    if resp.has_focus()
                                        && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::V))
                                    {
                                        let _ = self.try_stage_clipboard_image(ctx);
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
                                        self.submit_draft();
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
            });

        for u in to_fetch_media {
            self.request_image_once(&u, false);
        }
        for (tu, fu, is_vid) in retry_media_items {
            self.retry_failed_media(&tu, &fu, is_vid);
        }
    }

    fn ensure_unicode_fonts_for_ui(&mut self, ctx: &egui::Context, msgs: &[ChatMessage]) {
        if self.font_state.cjk_loaded && self.font_state.hangul_loaded {
            return;
        }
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
                            let _ = webbrowser::open(url);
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
        save_recent_emojis(&self.recent_emojis);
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
                ui.horizontal(|ui| {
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
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.emoji_search)
                                .hint_text("Tìm emoji...")
                                .desired_width(115.0),
                        );
                    });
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

    fn open_image_lightbox(&mut self, msgs: &[ChatMessage], thumb_url: &str, file_url: &str) {
        let mut items: Vec<LightboxItem> = msgs
            .iter()
            .filter(|m| {
                matches!(m.msg_type.as_str(), "chat.photo" | "chat.doodle" | "chat.gif")
                    && (!m.file_url.is_empty() || !m.thumb_url.is_empty())
            })
            .map(|m| LightboxItem {
                thumb_url: m.thumb_url.clone(),
                file_url: m.file_url.clone(),
                title: m.content.clone(),
            })
            .collect();

        let target_idx = items
            .iter()
            .position(|it| {
                (!file_url.is_empty() && it.file_url == file_url)
                    || (!thumb_url.is_empty() && it.thumb_url == thumb_url)
            })
            .unwrap_or_else(|| {
                items.push(LightboxItem {
                    thumb_url: thumb_url.to_string(),
                    file_url: file_url.to_string(),
                    title: "[Hình ảnh]".to_string(),
                });
                items.len() - 1
            });

        let target_url = items[target_idx].best_url().to_string();
        let needs_fetch = target_url.starts_with("https://") || target_url.starts_with("http://");
        if needs_fetch {
            let _ = self.worker.tx.send(UiCommand::FetchFullImage { url: target_url });
        }

        self.lightbox = Some(ImageLightboxState {
            items,
            index: target_idx,
            loading: needs_fetch,
            error: None,
            full_tex: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            status_note: None,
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
        let url = lb.items[next_idx].best_url().to_string();
        let has_matching = lb
            .full_tex
            .as_ref()
            .is_some_and(|(u, _, _, _, _, _)| u == &url);
        if !has_matching {
            lb.full_tex = None;
            let needs_fetch = url.starts_with("https://") || url.starts_with("http://");
            lb.loading = needs_fetch;
            if needs_fetch {
                let _ = self.worker.tx.send(UiCommand::FetchFullImage { url });
            }
        } else {
            lb.loading = false;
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
                let item = lb.items[lb.index].clone();
                let best_url = item.best_url().to_string();

                let tex_info: Option<LightboxTex> =
                    if let Some((u, tex, sz, w, h, _)) = &lb.full_tex {
                        if u == &best_url {
                            Some(LightboxTex {
                                tex: tex.clone(),
                                size: *sz,
                                full_dims: Some((*w, *h)),
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                    .or_else(|| {
                        self.media_textures
                            .get(&item.thumb_url)
                            .or_else(|| self.media_textures.get(&best_url))
                            .map(|(tex, sz)| LightboxTex {
                                tex: tex.clone(),
                                size: *sz,
                                full_dims: None,
                            })
                    });

                Frame::new()
                    .fill(t.header_bg)
                    .stroke(Stroke::new(1.0_f32, t.border))
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.set_width(screen_rect.width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("Ảnh {}/{}", lb.index + 1, total))
                                    .size(13.0)
                                    .strong()
                                    .color(t.text_primary),
                            );
                            let item_title = item.title.trim();
                            if !item_title.is_empty() && item_title != "[Hình ảnh]" {
                                ui.label(
                                    RichText::new(clamp_ui_text(item_title, 42))
                                        .size(11.5)
                                        .color(t.text_muted),
                                );
                            }
                            if let Some(LightboxTex {
                                full_dims: Some((w, h)),
                                ..
                            }) = tex_info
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
                            if lb.index > 0 && ui.small_button("◀ Trước").clicked() {
                                step_req = Some(lb.index - 1);
                            }
                            if lb.index + 1 < total && ui.small_button("Sau ▶").clicked() {
                                step_req = Some(lb.index + 1);
                            }
                            ui.separator();
                            if ui.small_button("−").on_hover_text("Thu nhỏ").clicked() {
                                lb.zoom = (lb.zoom / 1.25).clamp(0.25, 5.0);
                            }
                            ui.label(
                                RichText::new(format!("{}%", (lb.zoom * 100.0).round() as i32))
                                    .size(11.5)
                                    .color(t.text_primary),
                            );
                            if ui.small_button("+").on_hover_text("Phóng to").clicked() {
                                lb.zoom = (lb.zoom * 1.25).clamp(0.25, 5.0);
                            }
                            if ui.small_button("Vừa màn").clicked() {
                                lb.zoom = 1.0;
                                lb.pan = Vec2::ZERO;
                            }
                            let has_full_rgba = lb
                                .full_tex
                                .as_ref()
                                .is_some_and(|(u, _, _, _, _, _)| u == &best_url);
                            if has_full_rgba {
                                if ui.small_button("Sao chép ảnh").clicked() {
                                    copy_clicked = true;
                                }
                                if ui.small_button("Lưu ảnh PNG").clicked() {
                                    save_clicked = true;
                                }
                            }
                            if let Some(note) = &lb.status_note {
                                ui.label(RichText::new(note).size(11.5).color(t.online_dot));
                            }
                            if let Some(err) = &lb.error {
                                ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button("Đóng (Esc)").clicked() {
                                    close_req = true;
                                }
                            });
                        });
                    });

                let view_rect = Rect::from_min_max(
                    Pos2::new(screen_rect.left(), screen_rect.top() + 44.0),
                    screen_rect.max,
                );
                let vp_resp = ui.allocate_rect(view_rect, Sense::click_and_drag());
                if vp_resp.dragged() {
                    lb.pan += vp_resp.drag_delta();
                }
                if vp_resp.hovered() {
                    let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
                    if scroll_y.abs() > 0.5 {
                        let factor = if scroll_y > 0.0 { 1.12 } else { 1.0 / 1.12 };
                        lb.zoom = (lb.zoom * factor).clamp(0.25, 5.0);
                    }
                }
                if vp_resp.double_clicked() {
                    if (lb.zoom - 1.0).abs() < 0.15 {
                        lb.zoom = 2.0;
                    } else {
                        lb.zoom = 1.0;
                        lb.pan = Vec2::ZERO;
                    }
                }

                if let Some(LightboxTex { tex, size: sz, .. }) = tex_info {
                    let max_box = view_rect.size() * 0.88;
                    let base_scale = (max_box.x / sz.x.max(1.0))
                        .min(max_box.y / sz.y.max(1.0))
                        .min(1.6);
                    let disp = sz * (base_scale * lb.zoom);
                    let img_rect = Rect::from_center_size(view_rect.center() + lb.pan, disp);
                    ui.painter().image(
                        tex.id(),
                        img_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    ui.painter().text(
                        view_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "Đang tải hình ảnh...",
                        egui::FontId::proportional(15.0),
                        t.text_muted,
                    );
                }
            });

        if close_req {
            self.lightbox = None;
            return;
        }
        if let Some(next) = step_req {
            self.switch_lightbox_index(next);
            return;
        }
        if copy_clicked {
            if let Some(lb) = &mut self.lightbox {
                if let Some((_, _, _, w, h, rgba)) = &lb.full_tex {
                    match copy_image_rgba_to_clipboard(*w, *h, rgba) {
                        Ok(()) => lb.status_note = Some("Đã chép ảnh vào clipboard!".to_string()),
                        Err(e) => lb.error = Some(e),
                    }
                }
            }
        }
        if save_clicked {
            if let Some(lb) = &mut self.lightbox {
                if let Some((_, _, _, w, h, rgba)) = &lb.full_tex {
                    let default_name = format!("lvz-photo-{}.png", lb.index + 1);
                    match save_image_png_dialog(&default_name, *w as u32, *h as u32, rgba) {
                        Ok(Some(path)) => {
                            lb.status_note = Some(format!(
                                "Đã lưu: {}",
                                path.file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default()
                            ));
                        }
                        Ok(None) => {}
                        Err(e) => lb.error = Some(e),
                    }
                }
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
        open_lightbox: &mut Option<(String, String)>,
        open_map: &mut Option<MapCoords>,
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

        let bubble_max_w = (ui.available_width() - 40.0).clamp(180.0, 470.0);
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
                            if let Some((tex, sz)) = self.media_textures.get(&m.thumb_url).cloned()
                            {
                                let (_, frames, dur_ms) = parse_sprite_meta(&m.thumb_url);
                                let frames_f = frames.max(1) as f32;
                                let frame_w = sz.x / frames_f;
                                let scale = (130.0_f32 / sz.y.max(1.0)).min(1.0);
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
                                    if ui.ctx().input(|i| i.focused) {
                                        ui.ctx().request_repaint_after(
                                            std::time::Duration::from_millis(frame_ms as u64),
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
                            } else if !m.thumb_url.is_empty()
                                && self.failed_images.contains(&m.thumb_url)
                            {
                                ui.label(
                                    RichText::new("[Sticker — không tải được ảnh]")
                                        .size(12.5)
                                        .color(meta_color),
                                );
                            } else if !m.thumb_url.is_empty() {
                                ui.label(
                                    RichText::new("Đang tải sticker...")
                                        .size(12.0)
                                        .color(meta_color),
                                );
                            } else {
                                ui.label(RichText::new(&m.content).size(13.5).color(content_color));
                            }
                        } else if let Some(coords) =
                            extract_map_coords(&m.msg_type, &m.content, &m.file_url)
                        {
                            let map_card_resp = Frame::new()
                                .fill(t.card_bg)
                                .stroke(Stroke::new(1.0_f32, t.border))
                                .corner_radius(CornerRadius::same(t.widget_radius))
                                .inner_margin(Margin::same(8))
                                .show(ui, |ui| {
                                    ui.set_max_width(276.0);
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
                                        Vec2::new(256.0, 160.0),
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
                                            if let Some((tex, _)) = self.media_textures.get(&url) {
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
                                    clip_p.text(
                                        map_rect.max - Vec2::new(4.0, 3.0),
                                        egui::Align2::RIGHT_BOTTOM,
                                        "© OpenStreetMap",
                                        egui::FontId::proportional(9.5),
                                        Color32::from_rgb(40, 48, 60),
                                    );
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
                                            let _ = webbrowser::open(&google_maps_url(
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
                                    ui.set_max_width(420.0);
                                    if !m.thumb_url.is_empty() {
                                        if let Some((tex, sz)) =
                                            self.media_textures.get(&m.thumb_url).cloned()
                                        {
                                            let max_w = 240.0_f32;
                                            let scale = (max_w / sz.x.max(1.0)).min(1.0);
                                            let img_resp = ui.add(
                                                egui::Image::new((tex.id(), sz * scale))
                                                    .sense(Sense::click()),
                                            );
                                            if img_resp.clicked() {
                                                let _ = webbrowser::open(&card.url);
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
                                        let _ = webbrowser::open(&card.url);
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
                                            } else {
                                                self.expanded_links.insert(link_key.clone());
                                            }
                                        }
                                    }
                                    ui.add_space(3.0);
                                    ui.horizontal(|ui| {
                                        let short_u = clamp_ui_text(&card.url, 54);
                                        let url_resp = ui
                                            .add(
                                                egui::Label::new(
                                                    RichText::new(short_u)
                                                        .size(11.0)
                                                        .color(link_color)
                                                        .underline(),
                                                )
                                                .sense(Sense::click()),
                                            )
                                            .on_hover_text(&card.url);
                                        if url_resp.clicked() {
                                            let _ = webbrowser::open(&card.url);
                                        }
                                        if ui.small_button("Chép link").clicked() {
                                            ctx.copy_text(card.url.clone());
                                        }
                                    });
                                });
                            let cr = card_resp.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(cr.min, Pos2::new(cr.left() + 3.0, cr.bottom())),
                                CornerRadius::same(1),
                                t.accent,
                            );
                        } else {
                            let is_photo_msg = matches!(
                                m.msg_type.as_str(),
                                "chat.photo" | "chat.doodle" | "chat.gif"
                            );
                            let preview_u = if is_photo_msg {
                                best_preview_thumb_url(m, &self.failed_images)
                            } else {
                                m.thumb_url.as_str()
                            };
                            let mut hide_default_photo_label = false;
                            if !preview_u.is_empty() {
                                if let Some((tex, sz)) = self.media_textures.get(preview_u).cloned() {
                                    let max_w = 240.0_f32;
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
                                        *open_lightbox =
                                            Some((m.thumb_url.clone(), m.file_url.clone()));
                                    } else if is_photo_msg {
                                        img_w.on_hover_text("Nhấp để xem ảnh phóng to ngay trong LVZ");
                                    }
                                    ui.add_space(4.0);
                                    if m.msg_type == "chat.photo" && m.content == "[Hình ảnh]" {
                                        hide_default_photo_label = true;
                                    }
                                } else if self.failed_images.contains(preview_u) {
                                    ui.label(
                                        RichText::new("[Không tải được ảnh xem trước]")
                                            .size(11.5)
                                            .color(meta_color),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("Đang tải ảnh...")
                                            .size(11.5)
                                            .color(meta_color),
                                    );
                                }
                            } else if !m.thumb_url.is_empty() || (is_photo_msg && !m.file_url.is_empty()) {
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
                                        false,
                                    ));
                                }
                                if m.msg_type == "chat.photo" && m.content == "[Hình ảnh]" {
                                    hide_default_photo_label = true;
                                }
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

                        if !m.file_url.is_empty()
                            && !matches!(
                                m.msg_type.as_str(),
                                "chat.sticker" | "chat.recommended" | "chat.location.new"
                            )
                        {
                            let is_photo_msg = matches!(
                                m.msg_type.as_str(),
                                "chat.photo" | "chat.doodle" | "chat.gif"
                            );
                            if is_photo_msg {
                                if paint_ghost_chip(ui, "Xem ảnh", link_color, ghost_hover, 6)
                                    .on_hover_text("Mở trình xem ảnh nội bộ (phóng to, lưu PNG, chép ảnh)")
                                    .clicked()
                                {
                                    *open_lightbox =
                                        Some((m.thumb_url.clone(), m.file_url.clone()));
                                }
                            } else {
                                let btn_label = match m.msg_type.as_str() {
                                    "chat.video.msg" | "chat.video.live.msg" => "Mở video",
                                    "chat.voice" => "Nghe tin nhắn thoại",
                                    "chat.location.new" => "Mở bản đồ",
                                    _ => "Mở / Tải tệp",
                                };
                                if (m.file_url.starts_with("https://")
                                    || m.file_url.starts_with("http://"))
                                    && paint_ghost_chip(ui, btn_label, link_color, ghost_hover, 6)
                                        .on_hover_text(&m.file_url)
                                        .clicked()
                                {
                                    let _ = webbrowser::open(&m.file_url);
                                }
                            }
                        }

                        let menu_id = if !m.msg_id.is_empty() {
                            m.msg_id.clone()
                        } else {
                            m.cli_msg_id.clone()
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
        let mut open_lightbox_items: Option<(Vec<ChatMessage>, String, String)> = None;
        let mut open_map_coords: Option<MapCoords> = None;
        let mut jump_target: Option<(String, String, i64)> = None;
        let mut sync_current_tab = false;
        let mut open_dm_user: Option<(String, String, String)> = None;

        egui::SidePanel::right("zalo-conv-info")
            .default_width(300.0)
            .width_range(260.0..=380.0)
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
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Thông tin hội thoại")
                            .size(14.5)
                            .strong()
                            .color(t.text_primary),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if paint_pill_button(ui, "×", false, CornerRadius::same(9), &t)
                            .on_hover_text("Đóng (Ctrl+I)")
                            .clicked()
                        {
                            close_panel = true;
                        }
                    });
                });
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
                                self.show_chat_search = true;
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
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.group_member_filter)
                                    .hint_text("Lọc thành viên...")
                                    .desired_width((ui.available_width() - 62.0).max(90.0)),
                            );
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
                        });
                        if let Some(err) = self.group_members_error.get(&conv.id) {
                            ui.label(RichText::new(err).size(11.0).color(t.error_fg));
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
                            .cloned()
                            .unwrap_or((0, Vec::new()));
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
                                    if !m.avatar_url.is_empty()
                                        && !self.avatar_textures.contains_key(&m.avatar_url)
                                        && !self.failed_images.contains(&m.avatar_url)
                                    {
                                        queue_avatars.push(m.avatar_url.clone());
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
                                    let thumb_sz = ((ui.available_width() - 16.0) / 3.0).clamp(64.0, 92.0);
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
                                                let thumb_u = best_preview_thumb_url(item, &self.failed_images);
                                                let is_vid = item.msg_type.contains("video");
                                                let is_failed = !is_vid && thumb_u.is_empty();
                                                let fail_reason = if is_failed {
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
                                                    if is_failed && fail_reason.is_some() {
                                                        if ui.button("Thử tải lại ảnh").clicked() {
                                                            ctx_retry = true;
                                                            ui.close_menu();
                                                        }
                                                    } else if ui.button("Xem ảnh phóng to").clicked() {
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
                                                if ctx_retry || (resp.clicked() && is_failed && fail_reason.is_some()) {
                                                    retry_media.push((
                                                        item.thumb_url.clone(),
                                                        item.file_url.clone(),
                                                        false,
                                                    ));
                                                } else if resp.clicked() || ctx_open {
                                                    if is_vid {
                                                        let u = if !item.file_url.is_empty() {
                                                            &item.file_url
                                                        } else {
                                                            &item.thumb_url
                                                        };
                                                        if u.starts_with("http") {
                                                            let _ = webbrowser::open(u);
                                                        }
                                                    } else {
                                                        open_lightbox_items = Some((
                                                            items.clone(),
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
                                                } else if is_failed {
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
                                                    } else {
                                                        format!(
                                                            "{} • Không có đường dẫn ảnh hợp lệ",
                                                            format_search_ts(item.timestamp_ms)
                                                        )
                                                    };
                                                    resp.on_hover_text(tip);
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
                                    for item in &items {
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
                                                    } else if item.file_url.starts_with("http")
                                                        && paint_ghost_chip(
                                                            ui,
                                                            "Mở",
                                                            t.accent,
                                                            t.sidebar_item_hover,
                                                            6,
                                                        )
                                                        .clicked()
                                                    {
                                                        let _ = webbrowser::open(&item.file_url);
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
        if let Some((items, thumb_u, file_u)) = open_lightbox_items {
            self.open_image_lightbox(&items, &thumb_u, &file_u);
        }
        if let Some(c) = open_map_coords {
            self.open_map_viewer(c);
        }
        if let Some((cid, mid, ts)) = jump_target {
            self.jump_to_message(cid, mid, ts);
        }
        if let Some((uid, display_name, avatar_url)) = open_dm_user {
            let _ = self.worker.tx.send(UiCommand::OpenDirectChatWithUser {
                uid: uid.clone(),
                display_name,
                avatar_url,
            });
            self.selected_conv_id = Some(uid);
        }
    }

    fn render_global_search_modal(&mut self, ctx: &egui::Context) {
        let t = self.theme.spec();
        let mut open = self.show_global_search;
        let mut trigger_search = false;
        let mut lookup_phone = false;
        let mut jump_hit: Option<SearchHit> = None;
        let mut open_lightbox_global: Option<(String, String)> = None;
        let mut queue_media: Vec<String> = Vec::new();
        let mut retry_media: Vec<(String, String, bool)> = Vec::new();
        let mut open_conv_id: Option<String> = None;
        let mut open_dm: Option<PhoneLookupUser> = None;

        egui::Window::new("Tìm kiếm chung & tra số điện thoại")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(Vec2::new(680.0, 520.0))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let pill_w = (ui.available_width() - 78.0).max(180.0);
                    Frame::new()
                        .fill(t.input_bg)
                        .stroke(Stroke::new(1.0_f32, t.border))
                        .corner_radius(CornerRadius::same(12))
                        .inner_margin(Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            let te = ui.add(
                                egui::TextEdit::singleline(&mut self.global_search_query)
                                    .frame(false)
                                    .hint_text("Tìm hội thoại, tin nhắn, file, link trên toàn bộ lịch sử...")
                                    .desired_width((pill_w - 20.0).max(140.0)),
                            );
                            if te.changed()
                                || (te.has_focus()
                                    && ctx.input(|i| i.key_pressed(egui::Key::Enter)))
                            {
                                trigger_search = true;
                            }
                        });
                    if paint_pill_button(ui, "Tìm", false, CornerRadius::same(12), &t).clicked() {
                        trigger_search = true;
                    }
                });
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
                    trigger_search = true;
                }
                ui.add_space(8.0);
                let phone_cr = CornerRadius::same(if t.card_radius <= 4 { 4 } else { 12 });
                let phone_slot = ui.painter().add(Shape::Noop);
                let phone_resp = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .corner_radius(phone_cr)
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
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
                                            .frame(false)
                                            .hint_text("Ví dụ: 0912345678 hoặc +84...")
                                            .desired_width(175.0),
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
                            ui.horizontal(|ui| {
                                render_avatar_with_cache(
                                    ui,
                                    &self.avatar_textures,
                                    &u.avatar_url,
                                    &u.display_name,
                                    false,
                                    34.0,
                                    None,
                                );
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&u.display_name)
                                            .size(13.0)
                                            .strong()
                                            .color(t.text_primary),
                                    );
                                    ui.label(
                                        RichText::new(format!("{} • UID {}", u.phone, u.uid))
                                            .size(11.0)
                                            .color(t.text_muted),
                                    );
                                    if !u.status.is_empty() {
                                        ui.label(
                                            RichText::new(clamp_ui_text(&u.status, 65))
                                                .size(11.0)
                                                .color(t.text_muted),
                                        );
                                    }
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                                });
                            });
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
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&c.name)
                                                .size(13.0)
                                                .strong()
                                                .color(t.text_primary),
                                        );
                                        ui.label(
                                            RichText::new(if c.is_group {
                                                "[Hội thoại nhóm]"
                                            } else {
                                                "[Hội thoại 1-1]"
                                            })
                                            .size(11.0)
                                            .color(t.text_muted),
                                        );
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                                        });
                                    });
                                });
                            ui.add_space(4.0);
                        }
                        if self.global_search_scope == GlobalSearchScope::Media {
                            let cols = ((ui.available_width() + 8.0) / 132.0).floor().max(3.0) as usize;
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
                                                hit.msg.msg_type.contains("video"),
                                            ));
                                        } else if ev.open_preview {
                                            if hit.msg.msg_type.contains("video") {
                                                let u = if !hit.msg.file_url.is_empty() {
                                                    &hit.msg.file_url
                                                } else {
                                                    &hit.msg.thumb_url
                                                };
                                                if u.starts_with("http") {
                                                    let _ = webbrowser::open(u);
                                                }
                                            } else {
                                                open_lightbox_global = Some((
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
                                                if t_resp.clicked() {
                                                    let has_thumb = !best_preview_thumb_url(&hit.msg, &self.failed_images).is_empty();
                                                    if hit.msg.msg_type.contains("video") {
                                                        let u = if !hit.msg.file_url.is_empty() {
                                                            &hit.msg.file_url
                                                        } else {
                                                            &hit.msg.thumb_url
                                                        };
                                                        if u.starts_with("http") {
                                                            let _ = webbrowser::open(u);
                                                        }
                                                    } else if !has_thumb && item_failure_reason(&hit.msg, &self.failed_image_reasons).is_some() {
                                                        retry_media.push((
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                            false,
                                                        ));
                                                    } else {
                                                        open_lightbox_global = Some((
                                                            hit.msg.thumb_url.clone(),
                                                            hit.msg.file_url.clone(),
                                                        ));
                                                    }
                                                }
                                            }
                                            ui.vertical(|ui| {
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new(&hit.conv_name)
                                                            .size(13.0)
                                                            .strong()
                                                            .color(t.accent),
                                                    );
                                                    if hit.is_group {
                                                        ui.label(
                                                            RichText::new("[Nhóm]")
                                                                .size(11.0)
                                                                .color(t.text_muted),
                                                        );
                                                    }
                                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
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
                                                    });
                                                });
                                                let body = if !hit.msg.content.is_empty() {
                                                    clamp_ui_text(&hit.msg.content.replace('\n', " "), 110)
                                                } else {
                                                    hit.msg.file_url.clone()
                                                };
                                                if !body.is_empty() {
                                                    ui.label(
                                                        RichText::new(body)
                                                            .size(12.0)
                                                            .color(t.text_primary),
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

        self.show_global_search = open;
        for u in queue_media {
            self.request_image_once(&u, false);
        }
        for (tu, fu, is_vid) in retry_media {
            self.retry_failed_media(&tu, &fu, is_vid);
        }
        if let Some((thumb_u, file_u)) = open_lightbox_global {
            let items: Vec<ChatMessage> = self.global_search_hits.iter().map(|h| h.msg.clone()).collect();
            self.open_image_lightbox(&items, &thumb_u, &file_u);
        }
        if trigger_search {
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
            self.show_global_search = false;
            let _ = self.worker.tx.send(UiCommand::OpenDirectChatWithUser {
                uid: u.uid.clone(),
                display_name: u.display_name,
                avatar_url: u.avatar_url,
            });
            self.selected_conv_id = Some(u.uid);
        }
        if let Some(cid) = open_conv_id {
            self.show_global_search = false;
            self.select_conversation(cid);
        }
        if let Some(hit) = jump_hit {
            self.show_global_search = false;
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
        let mut queue_tiles: Vec<String> = Vec::new();
        let title = if mm.pick_mode {
            "Chọn và gửi vị trí trên bản đồ (OpenStreetMap)"
        } else {
            "Xem vị trí trên bản đồ (OpenStreetMap)"
        };

        egui::Window::new(title)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(Vec2::new(660.0, 560.0))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let se = ui.add(
                        egui::TextEdit::singleline(&mut mm.search_query)
                            .hint_text("Tìm địa điểm (Nominatim OSM)...")
                            .desired_width((ui.available_width() - 230.0).max(130.0)),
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
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Tọa độ:").size(11.5).color(t.text_muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut mm.coord_input)
                            .hint_text("lat, lon (VD: 10.7769, 106.7009)")
                            .desired_width(185.0),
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
                let map_size = Vec2::new(ui.available_width().max(320.0), 330.0);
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
                    let scroll_y = ctx.input(|i| i.smooth_scroll_delta.y);
                    if scroll_y > 1.0 {
                        mm.zoom = (mm.zoom + 1).min(18);
                    } else if scroll_y < -1.0 {
                        mm.zoom = mm.zoom.saturating_sub(1).max(4);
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
                for dy in -1..=1 {
                    let nty = cy + dy;
                    if nty < 0 || nty >= limit {
                        continue;
                    }
                    for dx in -2..=2 {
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
                        if let Some((tex, _)) = self.media_textures.get(&url) {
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
                let pin_pos = vc
                    + Vec2::new(
                        ((mtx_f - ctx_f) * 256.0) as f32,
                        ((mty_f - cty_f) * 256.0) as f32,
                    );
                if map_rect.expand(20.0).contains(pin_pos) {
                    clip_p.circle_filled(pin_pos, 10.0, Color32::from_rgb(225, 45, 57));
                    clip_p.circle_stroke(pin_pos, 10.0, Stroke::new(2.2_f32, Color32::WHITE));
                    clip_p.circle_filled(pin_pos, 3.0, Color32::WHITE);
                }
                clip_p.text(
                    map_rect.max - Vec2::new(6.0, 4.0),
                    egui::Align2::RIGHT_BOTTOM,
                    "© OpenStreetMap",
                    egui::FontId::proportional(10.0),
                    Color32::from_rgb(35, 42, 52),
                );
                ui.painter().rect_stroke(
                    map_rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0_f32, t.border),
                    egui::StrokeKind::Inside,
                );

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.small_button("Google Maps").clicked() {
                        let _ = webbrowser::open(&google_maps_url(mm.marker_lat, mm.marker_lon));
                    }
                    if ui.small_button("OpenStreetMap").clicked() {
                        let _ = webbrowser::open(&osm_web_url(
                            mm.marker_lat,
                            mm.marker_lon,
                            mm.zoom,
                        ));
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
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Nhãn vị trí:").size(12.0).color(t.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut mm.label)
                                .hint_text("Tên địa điểm...")
                                .desired_width((ui.available_width() - 110.0).max(140.0)),
                        );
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
                    });
                }
            });

        for u in queue_tiles {
            self.request_image_once(&u, false);
        }
        if trigger_place_search {
            let q = mm.search_query.trim().to_string();
            if !q.is_empty() {
                mm.searching = true;
                mm.error = None;
                let _ = self
                    .worker
                    .tx
                    .send(UiCommand::SearchMapPlaces { req_id: 0, query: q });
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

        egui::Window::new("Chuyển tiếp tin nhắn")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(Vec2::new(430.0, 480.0))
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
                        ui.label(RichText::new(preview).size(12.0).color(t.text_primary));
                    });
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::singleline(&mut fm.filter)
                        .hint_text("Tìm hội thoại để chuyển tiếp...")
                        .desired_width(ui.available_width()),
                );
                ui.add_space(6.0);
                let q = fm.filter.trim().to_lowercase();
                ScrollArea::vertical()
                    .id_salt("forward-conv-list")
                    .max_height(280.0)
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
                        ui.horizontal(|ui| {
                            let (dot_r, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                            ui.painter().circle_filled(dot_r.center(), 4.0, accent_col);
                            ui.label(
                                RichText::new(text)
                                    .size(12.5)
                                    .strong()
                                    .color(t.text_primary),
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
        match std::env::current_exe() {
            Ok(exe) => {
                let mut cmd = std::process::Command::new(exe);
                if let Some(p) = profile {
                    cmd.arg("--profile").arg(p);
                }
                match cmd.spawn() {
                    Ok(_) => {
                        self.account_launch_error = None;
                        self.new_profile_input = Storage::next_profile_name();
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

        egui::Window::new("Phong cách giao diện LVZ (Style Studio)")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(736.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Chọn style pastel gradient hoặc cổ điển cho LVZ (tự động lưu theo profile; bấm Ctrl+Shift+T để đổi nhanh).")
                        .size(12.0)
                        .color(t.text_muted),
                );
                ui.add_space(10.0);

                egui::Grid::new("lvz-theme-studio-grid")
                    .num_columns(3)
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
                                        ui.set_width(220.0);
                                        ui.set_max_width(220.0);
                                        let (preview_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(220.0, 54.0),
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
                                            Vec2::new(220.0, 20.0),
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
                            if idx % 3 == 2 {
                                ui.end_row();
                            }
                        }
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
        let saved_profiles = Storage::list_profiles();
        let next_auto = Storage::next_profile_name();
        let mut launch_target: Option<Option<String>> = None;

        egui::Window::new("Nhiều tài khoản LVZ (Multi-Account)")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(370.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(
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
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Mỗi profile có SQLite & session riêng (~47 MB RAM/cửa sổ), chạy song song không đụng nhau.")
                        .size(11.5)
                        .color(t.text_muted),
                );
                ui.add_space(10.0);

                if paint_gradient_cta_button(
                    ui,
                    &format!("+ Mở cửa sổ tài khoản mới ({next_auto})"),
                    Vec2::new(340.0, 34.0),
                    CornerRadius::same(12),
                    &t,
                )
                .clicked()
                {
                    launch_target = Some(Some(next_auto.clone()));
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label("Hoặc tên profile:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_profile_input)
                            .desired_width(150.0)
                            .hint_text("vd: acc2, work, shop"),
                    );
                    if ui.button("Mở").clicked() {
                        let clean = sanitize_profile_name(&self.new_profile_input);
                        launch_target = Some(clean);
                    }
                });

                ui.add_space(10.0);
                ui.separator();
                ui.label(RichText::new("Các profile đã có trên máy:").strong().size(12.5));
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label("• default (tài khoản chính)");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if current_label == "default" {
                            ui.label(RichText::new("Đang mở").size(11.5).color(t.online_dot));
                        } else if ui.small_button("Mở").clicked() {
                            launch_target = Some(None);
                        }
                    });
                });

                for p in &saved_profiles {
                    ui.horizontal(|ui| {
                        ui.label(format!("• {p}"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if &current_label == p {
                                ui.label(RichText::new("Đang mở").size(11.5).color(t.online_dot));
                            } else if ui.small_button("Mở").clicked() {
                                launch_target = Some(Some(p.clone()));
                            }
                        });
                    });
                }

                if let Some(err) = &self.account_launch_error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).size(11.5).color(t.error_fg));
                }
            });

        self.show_accounts_modal = open;
        if let Some(target) = launch_target {
            self.spawn_profile_instance(target.as_deref());
        }
    }
}

impl eframe::App for ZaloNativeApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_picker_results();
        self.drain_events(ctx);

        if let Some((_, _, started)) = &self.toast {
            if started.elapsed().as_secs_f32() >= 4.0 {
                self.toast = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }
        if let Some((_, started)) = &self.highlighted_msg {
            if started.elapsed().as_secs_f32() >= 6.0 {
                self.highlighted_msg = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(250));
            }
        }

        if ctx.input_mut(|i| {
            i.consume_key(egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, egui::Key::T)
        }) {
            let next = self.theme.next();
            self.set_theme(ctx, next);
        }
        if self.auth_phase == AuthPhase::Authenticated {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)) {
                self.show_global_search = !self.show_global_search;
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F)) {
                self.show_chat_search = !self.show_chat_search;
                if !self.show_chat_search {
                    self.chat_search_query.clear();
                    self.chat_search_kind = None;
                    self.chat_search_hits.clear();
                    self.chat_search_index = 0;
                    self.chat_search_loading = false;
                }
            }
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::I)) {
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
            if self.lightbox.is_none()
                && (self.map_modal.is_some()
                    || self.forward_modal.is_some()
                    || self.show_global_search
                    || self.show_chat_search)
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                if self.map_modal.is_some() {
                    self.map_modal = None;
                } else if self.forward_modal.is_some() {
                    self.forward_modal = None;
                } else if self.show_global_search {
                    self.show_global_search = false;
                } else {
                    self.show_chat_search = false;
                    self.chat_search_query.clear();
                    self.chat_search_kind = None;
                    self.chat_search_hits.clear();
                }
            }
        }

        if self.last_ram_sample.elapsed().as_secs_f32() >= 2.0 {
            self.ram = sample_current_process_ram();
            self.last_ram_sample = Instant::now();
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
        if self.lightbox.is_some() {
            self.render_image_lightbox(ctx);
        }
        if self.show_accounts_modal {
            self.render_accounts_modal(ctx);
        }
        if self.show_theme_modal {
            self.render_theme_modal(ctx);
        }
        self.render_toast_overlay(ctx);
    }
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
            if !equal_width && avail_w < 360.0 {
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

fn is_visual_media_msg(m: &ChatMessage) -> bool {
    matches!(
        m.msg_type.as_str(),
        "chat.photo" | "chat.doodle" | "chat.gif" | "chat.video.msg" | "chat.video.live.msg"
    )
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
    base.ends_with(".jxl")
}

fn best_preview_thumb_url<'a>(m: &'a ChatMessage, failed: &HashSet<String>) -> &'a str {
    let thumb = m.thumb_url.trim();
    let file = m.file_url.trim();
    // Pass 1: prefer directly decodable non-JXL URLs.
    if is_http_candidate(thumb, failed) && !is_jxl_url(thumb) {
        return thumb;
    }
    if !m.msg_type.contains("video") && is_http_candidate(file, failed) && !is_jxl_url(file) {
        return file;
    }
    // Pass 2: allow .jxl URLs so protocol::fetch_and_decode_image resolves their /jpg/ CDN variant.
    if is_http_candidate(thumb, failed) {
        return thumb;
    }
    if !m.msg_type.contains("video") && is_http_candidate(file, failed) {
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
    let thumb_u = best_preview_thumb_url(item, failed_images);
    if !thumb_u.is_empty()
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
        let placeholder = if item.msg_type.contains("video") {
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
    if item.msg_type.contains("video") {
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
    };
    let inner_w = (card_w - 8.0).max(60.0);
    let card_cr = CornerRadius::same(if t.widget_radius <= 4 { 4 } else { 10 });
    let card_stroke = if selected {
        Stroke::new(1.5_f32, t.accent)
    } else {
        Stroke::new(1.0_f32, t.border)
    };
    let thumb_u = best_preview_thumb_url(msg, failed_images);
    let fail_reason = if !msg.msg_type.contains("video") && thumb_u.is_empty() {
        item_failure_reason(msg, failed_reasons)
    } else {
        None
    };
    let is_failed_thumb = fail_reason.is_some();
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
                if is_failed_thumb {
                    if ui.button("Thử tải lại ảnh").clicked() {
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
                if is_failed_thumb {
                    act.retry_media = true;
                } else {
                    act.open_preview = true;
                }
            } else if is_failed_thumb {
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
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.label(
                    RichText::new(format_search_ts(msg.timestamp_ms))
                        .size(9.5)
                        .color(t.text_muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !msg.msg_id.is_empty()
                        && !msg.msg_id.starts_with("cloud-")
                        && paint_ghost_chip(ui, "Tới tin", t.accent, t.sidebar_item_hover, 6)
                            .on_hover_text("Nhảy tới đúng tin nhắn này trong hội thoại")
                            .clicked()
                    {
                        act.jump_msg = true;
                    }
                });
            });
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
    toggle_pin: Option<(String, bool)>,
    toggle_unread: Option<(String, bool)>,
    open_info: Option<String>,
}

struct ChatHeaderActions {
    mobile_sync: bool,
    full_resync: bool,
    refresh: bool,
    test_notify: bool,
    toggle_search: bool,
    toggle_info: bool,
    left_rect: Rect,
    right_rect: Rect,
    #[cfg_attr(not(test), allow(dead_code))]
    sync_btn_rect: Rect,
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
    if !avatar_url.is_empty() {
        if let Some(tex) = avatar_textures.get(avatar_url) {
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
    let mut to_fetch_avatars: Vec<String> = Vec::new();
    let mut clicked_conv: Option<String> = None;
    let mut open_global_search = false;
    let mut toggle_pin: Option<(String, bool)> = None;
    let mut toggle_unread: Option<(String, bool)> = None;
    let mut open_info: Option<String> = None;

    let panel_resp = egui::SidePanel::left("zalo-conv-list")
        .default_width(300.0)
        .width_range(240.0..=420.0)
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
                                                .frame(false)
                                                .hint_text("Tìm hội thoại...")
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
                        if !c.avatar_url.is_empty()
                            && !avatar_textures.contains_key(&c.avatar_url)
                            && !failed_images.contains(&c.avatar_url)
                        {
                            to_fetch_avatars.push(c.avatar_url.clone());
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
                                                            let badge_fg = if t.has_gradients {
                                                                t.accent_fg
                                                            } else {
                                                                t.badge_fg
                                                            };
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
                                                                        .color(badge_fg),
                                                                    );
                                                                });
                                                            if t.has_gradients {
                                                                paint_gradient_card_bg(
                                                                    ui.painter(),
                                                                    badge_slot,
                                                                    badge_resp.response.rect,
                                                                    badge_cr,
                                                                    &t.accent_stops(),
                                                                    GradientAxis::Horizontal,
                                                                    None,
                                                                    None,
                                                                );
                                                            } else {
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
        toggle_pin,
        toggle_unread,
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
    t: ThemeSpec,
) -> ChatHeaderActions {
    let mut actions = ChatHeaderActions {
        mobile_sync: false,
        full_resync: false,
        refresh: false,
        test_notify: false,
        toggle_search: false,
        toggle_info: false,
        left_rect: Rect::NOTHING,
        right_rect: Rect::NOTHING,
        sync_btn_rect: Rect::NOTHING,
    };

    let header_frame = Frame::new()
        .fill(t.surface_glass)
        .inner_margin(Margin::symmetric(16, 10))
        .show(ui, |ui| {
            let header_w = ui.available_width().max(200.0);
            ui.allocate_ui_with_layout(
                Vec2::new(header_w, 42.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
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

                    // 1. Compact Status + RAM Pill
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
                    ram_resp.response.on_hover_text(status_tip);

                    // 2. Đồng bộ ▾ Dropdown Pill
                    let sync_popup_id = ui.make_persistent_id("lvz-header-sync-menu");
                    let sync_open = ui.memory(|m| m.is_popup_open(sync_popup_id));
                    let sync_label = if header_w < 360.0 {
                        "Đ.bộ ▾"
                    } else {
                        "Đồng bộ ▾"
                    };
                    let sync_btn = paint_pill_button(
                        ui,
                        sync_label,
                        sync_open,
                        CornerRadius::same(12),
                        &t,
                    )
                    .on_hover_text("Đồng bộ ĐT, đồng bộ sâu, làm mới & test thông báo");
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
                        },
                    );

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
                    }

                    // Left Title & Avatar clamped strictly within remaining width
                    let left_avail_w = ui.available_width().max(20.0);
                    let left_resp = ui.allocate_ui_with_layout(
                        Vec2::new(left_avail_w, 38.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_max_width(left_avail_w);
                            if let Some(conv) = selected {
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
                                let title_w = ui.available_width().max(16.0);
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
}
