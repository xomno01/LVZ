//! Core data models and UI <-> Worker channel messages.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

pub use crate::config::LoginClientMode;
pub use crate::pin_lock::PinStatusSnapshot;

fn default_session_api_type() -> u32 {
    crate::config::API_TYPE
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub uid: String,
    pub dkey: String,
    pub display_name: String,
    pub phone_number: String,
    pub self_avatar_url: String,
    pub send2me_id: String,
    pub imei: String,
    pub zpw_sek: String,
    pub zpw_enk: String,
    pub zpw_ws: Vec<String>,
    pub service_map: HashMap<String, Vec<String>>,
    #[serde(default = "default_session_api_type")]
    pub api_type: u32,
    #[serde(default)]
    pub sharefile_restricted_exts: Vec<String>,
    #[serde(default)]
    pub sharefile_chunk_size: usize,
    #[serde(default)]
    pub sharefile_max_bytes: u64,
}

impl SessionInfo {
    pub fn api_type(&self) -> u32 {
        if self.api_type == 0 {
            crate::config::API_TYPE
        } else {
            self.api_type
        }
    }

    pub fn domain_for(&self, key: &str, fallback: &str) -> String {
        self.service_map
            .get(key)
            .and_then(|list| list.first())
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| fallback.to_string())
    }

    pub fn domains_for(&self, key: &str, fallback: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(list) = self.service_map.get(key) {
            for raw in list {
                let cleaned = raw.trim().trim_end_matches('/');
                if !cleaned.is_empty() && !out.iter().any(|existing: &String| existing == cleaned) {
                    out.push(cleaned.to_string());
                }
            }
        }
        let fb = fallback.trim().trim_end_matches('/');
        if !fb.is_empty() && !out.iter().any(|existing| existing == fb) {
            out.push(fb.to_string());
        }
        out
    }

    pub fn upload_chunk_size(&self) -> usize {
        if (64_000..=10 * 1024 * 1024).contains(&self.sharefile_chunk_size) {
            self.sharefile_chunk_size
        } else {
            256_000
        }
    }

    pub fn max_file_size_bytes(&self) -> u64 {
        if self.sharefile_max_bytes > 0 {
            self.sharefile_max_bytes
                .clamp(100 * 1024 * 1024, 1024 * 1024 * 1024)
        } else {
            300 * 1024 * 1024
        }
    }

    pub fn all_restricted_file_exts(&self) -> Vec<String> {
        let mut out: Vec<String> = crate::config::ZALO_UNSUPPORTED_FILE_EXTS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        for ext in &self.sharefile_restricted_exts {
            let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
            if !norm.is_empty() && !out.iter().any(|existing| existing == &norm) {
                out.push(norm);
            }
        }
        out
    }

    pub fn is_restricted_file_ext(&self, ext_lower: &str) -> bool {
        let norm = ext_lower.trim().trim_start_matches('.').to_ascii_lowercase();
        if norm.is_empty() {
            return false;
        }
        crate::config::ZALO_UNSUPPORTED_FILE_EXTS.contains(&norm.as_str())
            || self
                .sharefile_restricted_exts
                .iter()
                .any(|e| e.trim().trim_start_matches('.').eq_ignore_ascii_case(&norm))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QrData {
    pub base64_qr: String,
    pub chk_wait_scan: String,
    pub chk_wait_cfirm: String,
    pub qr_timeout: u64,
    pub qr_retry: u32,
    pub qr_cnt: String,
    pub token_id: String,
}

#[derive(Debug, Clone)]
pub struct Conversation {
    pub id: String,
    pub peer_id: String,
    pub name: String,
    pub is_group: bool,
    pub is_pinned: bool,
    pub last_message: String,
    pub last_ts: i64,
    pub unread_count: i32,
    pub avatar_url: String,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub msg_id: String,
    pub cli_msg_id: String,
    pub conv_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
    pub thumb_url: String,
    pub file_url: String,
    pub quote_preview: String,
    pub reactions: String,
    pub timestamp_ms: i64,
    pub is_self: bool,
    pub msg_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedMessage {
    pub topic_id: String,
    pub topic_type: i32,
    pub conv_id: String,
    pub msg_id: String,
    pub cli_msg_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub preview: String,
    pub thumb_url: String,
    pub href: String,
    pub create_time_ms: i64,
    pub msg_timestamp_ms: i64,
    pub board_version: i64,
}

impl PinnedMessage {
    pub fn kind_label(&self) -> &'static str {
        match self.topic_type {
            crate::config::board_topic_type::TEXT => "Ghi chú",
            crate::config::board_topic_type::LINK => "Liên kết",
            crate::config::board_topic_type::MESSAGE => "Tin nhắn",
            crate::config::board_topic_type::POLL => "Bình chọn",
            crate::config::board_topic_type::REMINDER => "Nhắc hẹn",
            _ => "Đã ghim",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StickerItem {
    pub id: i64,
    pub cate_id: i64,
    pub stype: i32,
    pub preview_url: String,
    pub sprite_url: String,
    pub total_frames: u32,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConvMediaKind {
    PhotoVideo,
    File,
    Link,
    Location,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalSearchScope {
    All,
    Conversations,
    Messages,
    Media,
    Files,
    Links,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub conv_id: String,
    pub conv_name: String,
    pub is_group: bool,
    pub msg: ChatMessage,
}

#[derive(Debug, Clone)]
pub struct GroupMemberItem {
    pub uid: String,
    pub name: String,
    pub avatar_url: String,
    pub role: String,
}

#[derive(Debug, Clone)]
pub struct PhoneLookupUser {
    pub uid: String,
    pub display_name: String,
    pub avatar_url: String,
    pub status: String,
    pub phone: String,
}

#[derive(Debug, Clone)]
pub struct PlaceHit {
    pub display_name: String,
    pub lat: f64,
    pub lon: f64,
}

pub const AI_CONV_ID: &str = "__lvz_ai_assistant__";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiChatMode {
    Chat,
    WebSearch,
    GenerateImage,
    ReadFile,
    TranslateFile,
    CreateFile,
    SummarizeChat,
    TranslateChat,
}

impl AiChatMode {
    pub fn as_rpc_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::WebSearch => "web_search",
            Self::GenerateImage => "generate_image",
            Self::ReadFile => "read_file",
            Self::TranslateFile => "translate_file",
            Self::CreateFile => "create_file",
            Self::SummarizeChat => "summarize_chat",
            Self::TranslateChat => "translate_chat",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Chat => "Chat AI",
            Self::WebSearch => "Tìm Web",
            Self::GenerateImage => "Tạo ảnh",
            Self::ReadFile => "Đọc/Tóm tắt File",
            Self::TranslateFile => "Dịch File/PDF",
            Self::CreateFile => "Tạo & Xuất File",
            Self::SummarizeChat => "Tóm tắt Chat",
            Self::TranslateChat => "Dịch Chat",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiFileAction {
    Summarize,
    Translate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCitation {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiMessageRecord {
    pub id: String,
    pub role: String,
    pub mode: String,
    pub content: String,
    pub attachment_name: String,
    pub attachment_path: String,
    pub image_path: String,
    pub file_path: String,
    pub file_name: String,
    pub file_size: u64,
    pub citations: Vec<AiCitation>,
    pub timestamp_ms: i64,
    pub is_error: bool,
    pub streaming: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiModelItem {
    pub id: String,
    pub display_name: String,
    pub owned_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiAddonAssetInfo {
    pub version: String,
    pub tag_name: String,
    pub asset_name: String,
    pub download_url: String,
    pub asset_size: u64,
    pub sha256_hex: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiAddonSettings {
    pub enabled: bool,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub wire_api: String,
    pub custom_headers: Vec<(String, String)>,
    pub web_search: bool,
    pub image_generation: bool,
    pub prompt_dismissed: bool,
    pub custom_addon_path: String,
    pub installed_version: String,
}

impl Default for AiAddonSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            model: "gpt-4.1".to_string(),
            wire_api: "responses".to_string(),
            custom_headers: Vec::new(),
            web_search: true,
            image_generation: true,
            prompt_dismissed: false,
            custom_addon_path: String::new(),
            installed_version: String::new(),
        }
    }
}

const NOTIFICATION_SETTINGS_FILE: &str = "notification_settings.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationCategory {
    DirectMessage,
    GroupMessage,
    IncomingCall,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub direct_messages: bool,
    #[serde(default = "default_true")]
    pub group_messages: bool,
    #[serde(default = "default_true")]
    pub incoming_calls: bool,
    #[serde(default = "default_true")]
    pub play_sound: bool,
    #[serde(default = "default_true")]
    pub flash_taskbar: bool,
    #[serde(default = "default_true")]
    pub show_preview: bool,
    pub mute_active_focused_conv: bool,
    pub muted_conv_ids: BTreeSet<String>,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            direct_messages: true,
            group_messages: true,
            incoming_calls: true,
            play_sound: true,
            flash_taskbar: true,
            show_preview: true,
            mute_active_focused_conv: false,
            muted_conv_ids: BTreeSet::new(),
        }
    }
}

impl NotificationSettings {
    pub fn is_conv_muted(&self, conv_id: &str) -> bool {
        let key = conv_id.trim();
        !key.is_empty() && self.muted_conv_ids.contains(key)
    }

    pub fn toggle_conv_muted(&mut self, conv_id: &str) -> bool {
        let key = conv_id.trim();
        if key.is_empty() {
            return false;
        }
        if self.muted_conv_ids.contains(key) {
            self.muted_conv_ids.remove(key);
            false
        } else {
            self.muted_conv_ids.insert(key.to_string());
            true
        }
    }

    pub fn should_notify(
        &self,
        category: NotificationCategory,
        conv_id: Option<&str>,
        active_conv_id: Option<&str>,
        window_focused: bool,
    ) -> bool {
        if !self.enabled {
            return false;
        }
        let cat_enabled = match category {
            NotificationCategory::DirectMessage => self.direct_messages,
            NotificationCategory::GroupMessage => self.group_messages,
            NotificationCategory::IncomingCall => self.incoming_calls,
        };
        if !cat_enabled {
            return false;
        }
        if matches!(
            category,
            NotificationCategory::DirectMessage | NotificationCategory::GroupMessage
        ) {
            if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
                if self.muted_conv_ids.contains(cid) {
                    return false;
                }
                if self.mute_active_focused_conv
                    && window_focused
                    && active_conv_id.map(str::trim) == Some(cid)
                {
                    return false;
                }
            }
        }
        true
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(NOTIFICATION_SETTINGS_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save_to_dir(&self, dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let target = dir.join(NOTIFICATION_SETTINGS_FILE);
            let tmp = dir.join(format!("{NOTIFICATION_SETTINGS_FILE}.tmp"));
            if std::fs::write(&tmp, json.as_bytes()).is_ok() {
                if std::fs::rename(&tmp, &target).is_err() {
                    let _ = std::fs::write(&target, json.as_bytes());
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::write(&target, json.as_bytes());
            }
        }
    }

    pub fn load_saved() -> Self {
        Self::load_from_dir(&crate::storage::Storage::data_dir())
    }

    pub fn save(&self) {
        self.save_to_dir(&crate::storage::Storage::data_dir());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsStatus {
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPhase {
    Initializing,
    RequestingQr,
    WaitingScan,
    ScannedWaitingConfirm { user_name: String },
    #[allow(dead_code)]
    OfflineRetry(String),
    Expired(String),
    Error(String),
    Authenticated,
}

/// Commands sent from UI thread -> Tokio worker.
#[derive(Debug, Clone)]
pub enum UiCommand {
    RefreshQr,
    #[allow(dead_code)]
    RetrySessionLogin,
    RefreshConversations,
    FullResync,
    SyncFromMobile,
    CancelMobileSync,
    LoadOlderHistory {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        oldest_msg_id: String,
    },
    LoadConversationHistory {
        conv_id: String,
        peer_id: String,
        is_group: bool,
    },
    FetchImage {
        url: String,
        is_avatar: bool,
    },
    FetchFullImage {
        url: String,
    },
    SendMessage {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        text: String,
    },
    SendPhotoBytes {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        filename: String,
        bytes: Vec<u8>,
        width: u32,
        height: u32,
        caption: String,
    },
    SendFilePath {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        path: PathBuf,
    },
    DownloadAttachedFile {
        req_id: u64,
        url: String,
        suggested_name: String,
        dest_path: Option<PathBuf>,
    },
    FinalizeStagedDownload {
        req_id: u64,
        staged_path: PathBuf,
        dest_path: PathBuf,
    },
    LoadStickerPack {
        cate_id: i64,
    },
    SendSticker {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        sticker_id: i64,
        cate_id: i64,
        stype: i32,
        preview_url: String,
    },
    SendQuote {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        text: String,
        target: Box<ChatMessage>,
    },
    SendReaction {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        msg_id: String,
        cli_msg_id: String,
        msg_type: String,
        r_icon: String,
        r_type: i32,
    },
    UndoMessage {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        msg_id: String,
        cli_msg_id: String,
    },
    SendTyping {
        peer_id: String,
        is_group: bool,
    },
    SendSeen {
        #[allow(dead_code)]
        conv_id: String,
        peer_id: String,
        is_group: bool,
        msg_id: String,
        cli_msg_id: String,
        sender_id: String,
        msg_type: String,
    },
    MarkRead {
        conv_id: String,
    },
    SearchInConversation {
        req_id: u64,
        conv_id: String,
        query: String,
        media_filter: Option<ConvMediaKind>,
    },
    SearchGlobal {
        req_id: u64,
        query: String,
        scope: GlobalSearchScope,
    },
    LoadMessagesAround {
        req_id: u64,
        conv_id: String,
        target_msg_id: String,
        target_ts: i64,
    },
    LoadLatestMessages {
        conv_id: String,
    },
    LoadConversationMedia {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        kind: ConvMediaKind,
        fetch_remote: bool,
    },
    LoadGroupMembers {
        conv_id: String,
        peer_id: String,
    },
    TogglePinConversation {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        pin: bool,
    },
    ToggleMarkUnread {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        mark_unread: bool,
    },
    DeleteMessageOnlyMe {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        msg: Box<ChatMessage>,
    },
    ForwardMessage {
        target_conv_id: String,
        target_peer_id: String,
        target_is_group: bool,
        msg: Box<ChatMessage>,
    },
    LookupUserByPhone {
        phone: String,
    },
    OpenDirectChatWithUser {
        uid: String,
        display_name: String,
        avatar_url: String,
    },
    SearchMapPlaces {
        req_id: u64,
        query: String,
    },
    SendLocation {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        lat: f64,
        lon: f64,
        label: String,
    },
    StartCall {
        conv_id: String,
        peer_id: String,
        is_video: bool,
    },
    StartGroupCall {
        conv_id: String,
        peer_id: String,
        is_video: bool,
        callee_ids: Vec<String>,
    },
    EndCall,
    CheckForUpdates {
        manual: bool,
    },
    DownloadUpdate {
        release: Box<crate::updater::UpdateReleaseInfo>,
    },
    CancelUpdateDownload,
    CheckAiAddonRelease {
        manual: bool,
    },
    InstallAiAddonFromGitHub {
        asset: Option<Box<AiAddonAssetInfo>>,
    },
    CancelAiAddonDownload,
    UseLocalAiAddonPath {
        path: PathBuf,
    },
    DismissAiOptionalPrompt,
    SetAiAddonEnabled {
        enabled: bool,
    },
    SaveAiSettings {
        settings: Box<AiAddonSettings>,
    },
    FetchAiModels,
    SendAiTask {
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
    },
    AiAnalyzeRemoteZaloFile {
        req_id: u64,
        url: String,
        filename: String,
        action: AiFileAction,
        target_lang: String,
    },
    CancelAiTask {
        req_id: u64,
    },
    ClearAiHistory,
    SetupPin {
        current_pin: Option<String>,
        new_pin: String,
        auto_lock_secs: u32,
    },
    UpdatePinAutoLock {
        auto_lock_secs: u32,
    },
    SetPinEnabled {
        current_pin: String,
        enabled: bool,
    },
    LockNow,
    UnlockWithPin {
        pin: String,
    },
    StartForgotPinQrRecovery,
    StartConvPinQrRecovery {
        conv_id: String,
    },
    CancelForgotPinQrRecovery,
    SetLoginClientMode {
        mode: LoginClientMode,
        relogin: bool,
    },
    LoadPinnedMessages {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        force_remote: bool,
    },
    PinMessage {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        msg: Box<ChatMessage>,
    },
    UnpinMessage {
        conv_id: String,
        peer_id: String,
        is_group: bool,
        topic_id: String,
        topic_type: i32,
    },
    Shutdown,
    Logout,
}

/// Events pushed from Tokio worker -> UI thread.
#[derive(Debug, Clone)]
pub enum AppEvent {
    Log(String),
    AuthPhaseChanged(AuthPhase),
    QrImageReady {
        png_bytes: Vec<u8>,
    },
    LoggedIn {
        uid: String,
        display_name: String,
        avatar_url: String,
    },
    SelfProfileUpdated {
        display_name: String,
        avatar_url: String,
    },
    SyncStatusChanged(String),
    MobileSyncProgress {
        active: bool,
        message: String,
    },
    ConversationsLoaded(Vec<Conversation>),
    ConversationUpdated(Conversation),
    PinnedMessagesLoaded {
        conv_id: String,
        items: Vec<PinnedMessage>,
        #[allow(dead_code)]
        board_version: i64,
    },
    MessagesLoaded {
        conv_id: String,
        messages: Vec<ChatMessage>,
    },
    HistoryLoadDone {
        conv_id: String,
        #[allow(dead_code)]
        added: usize,
        note: String,
    },
    IncomingMessage(ChatMessage),
    MessageSent(ChatMessage),
    MessageUpdated(ChatMessage),
    NotifyUser {
        conv_id: String,
        category: NotificationCategory,
        title: String,
        body: String,
    },
    SendFailed {
        #[allow(dead_code)]
        conv_id: String,
        error: String,
    },
    UploadStatus {
        #[allow(dead_code)]
        conv_id: String,
        message: Option<String>,
    },
    FileDownloadProgress {
        req_id: u64,
        filename: String,
        downloaded: u64,
        total: Option<u64>,
    },
    FileDownloadReadyForSaveAs {
        req_id: u64,
        staged_path: PathBuf,
        filename: String,
        bytes: u64,
    },
    FileDownloadCompleted {
        req_id: u64,
        path: PathBuf,
        filename: String,
        bytes: u64,
    },
    FileDownloadFailed {
        req_id: u64,
        error: String,
    },
    ImageReady {
        url: String,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
        is_avatar: bool,
    },
    ImageFailed {
        url: String,
        reason: String,
    },
    FullImageReady {
        url: String,
        width: usize,
        height: usize,
        rgba: Vec<u8>,
    },
    FullImageFailed {
        url: String,
        error: String,
    },
    StickerPackLoaded {
        cate_id: i64,
        items: Vec<StickerItem>,
    },
    #[allow(dead_code)]
    StickerPackFailed {
        cate_id: i64,
        error: String,
    },
    InChatSearchResults {
        #[allow(dead_code)]
        req_id: u64,
        conv_id: String,
        query: String,
        hits: Vec<ChatMessage>,
    },
    GlobalSearchResults {
        #[allow(dead_code)]
        req_id: u64,
        query: String,
        convs: Vec<Conversation>,
        hits: Vec<SearchHit>,
    },
    MessagesLoadedAround {
        #[allow(dead_code)]
        req_id: u64,
        conv_id: String,
        messages: Vec<ChatMessage>,
        target_msg_id: String,
    },
    ConversationMediaLoaded {
        conv_id: String,
        kind: ConvMediaKind,
        items: Vec<ChatMessage>,
        total_in_conv: usize,
        #[allow(dead_code)]
        remote_syncing: bool,
    },
    GroupMembersLoaded {
        conv_id: String,
        total_members: usize,
        members: Vec<GroupMemberItem>,
    },
    #[allow(dead_code)]
    GroupMembersFailed {
        conv_id: String,
        error: String,
    },
    PhoneLookupResult {
        #[allow(dead_code)]
        phone: String,
        result: Result<PhoneLookupUser, String>,
    },
    MapPlacesLoaded {
        #[allow(dead_code)]
        req_id: u64,
        #[allow(dead_code)]
        query: String,
        places: Result<Vec<PlaceHit>, String>,
    },
    MessageRemoved {
        conv_id: String,
        msg_id: String,
    },
    ToastNotice {
        message: String,
        is_error: bool,
    },
    CallStatusChanged {
        available: bool,
        in_call: bool,
        summary: String,
    },
    UpdateCheckStarted {
        manual: bool,
    },
    UpdateAvailable {
        release: Box<crate::updater::UpdateReleaseInfo>,
        manual: bool,
    },
    UpdateUpToDate {
        current_version: String,
        manual: bool,
    },
    UpdateCheckFailed {
        error: String,
        manual: bool,
    },
    UpdateDownloadProgress {
        downloaded: u64,
        total: u64,
    },
    UpdateReadyToInstall {
        installer_path: std::path::PathBuf,
        version: String,
        sha256_verified: bool,
    },
    UpdateDownloadFailed {
        error: String,
    },
    AiRuntimeBooted {
        addon_installed: bool,
        addon_path: Option<PathBuf>,
        adjacent_path: Option<PathBuf>,
        settings: Box<AiAddonSettings>,
        history: Vec<AiMessageRecord>,
    },
    AiAddonAssetDiscovered {
        asset: Option<Box<AiAddonAssetInfo>>,
        manual: bool,
    },
    AiAddonDownloadProgress {
        downloaded: u64,
        total: u64,
    },
    AiAddonInstalled {
        addon_path: PathBuf,
        version: String,
        sha256_verified: bool,
    },
    AiAddonDownloadFailed {
        error: String,
    },
    AiModelsLoaded {
        models: Vec<AiModelItem>,
    },
    AiModelsFailed {
        error: String,
    },
    AiTaskStarted {
        record: Box<AiMessageRecord>,
    },
    AiTaskStatus {
        req_id: u64,
        message: String,
    },
    AiTaskDelta {
        req_id: u64,
        delta: String,
    },
    AiTaskCompleted {
        req_id: u64,
        record: Box<AiMessageRecord>,
    },
    AiTaskFailed {
        req_id: u64,
        error: String,
    },
    AiHistoryCleared,
    PinStateChanged(PinStatusSnapshot),
    PinVerifyFailed {
        error: String,
        state: PinStatusSnapshot,
    },
    ConvPinQrRecovered {
        conv_id: String,
    },
    LoginClientModeChanged(LoginClientMode),
    WsStatusChanged(WsStatus),
    LoggedOut,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_settings_filtering_and_roundtrip_persistence() {
        let mut s = NotificationSettings::default();
        assert!(s.should_notify(NotificationCategory::DirectMessage, Some("u1"), None, false));
        assert!(s.should_notify(NotificationCategory::GroupMessage, Some("g1"), None, false));
        assert!(s.should_notify(NotificationCategory::IncomingCall, Some("u1"), None, false));

        // Category switches
        s.group_messages = false;
        assert!(!s.should_notify(NotificationCategory::GroupMessage, Some("g1"), None, false));
        assert!(s.should_notify(NotificationCategory::DirectMessage, Some("u1"), None, false));
        s.group_messages = true;

        s.incoming_calls = false;
        assert!(!s.should_notify(NotificationCategory::IncomingCall, Some("u1"), None, false));
        s.incoming_calls = true;

        // Per-conversation mute
        assert!(s.toggle_conv_muted("g_noisy"));
        assert!(s.is_conv_muted("g_noisy"));
        assert!(!s.should_notify(NotificationCategory::GroupMessage, Some("g_noisy"), None, false));
        assert!(s.should_notify(NotificationCategory::IncomingCall, Some("g_noisy"), None, false));
        assert!(!s.toggle_conv_muted("g_noisy"));
        assert!(!s.is_conv_muted("g_noisy"));

        // Mute active focused conversation
        s.mute_active_focused_conv = true;
        assert!(!s.should_notify(NotificationCategory::DirectMessage, Some("u1"), Some("u1"), true));
        assert!(s.should_notify(NotificationCategory::DirectMessage, Some("u1"), Some("u1"), false));
        assert!(s.should_notify(NotificationCategory::DirectMessage, Some("u2"), Some("u1"), true));

        // Master switch disables everything
        s.enabled = false;
        assert!(!s.should_notify(NotificationCategory::DirectMessage, Some("u2"), None, false));
        assert!(!s.should_notify(NotificationCategory::IncomingCall, Some("u2"), None, false));

        // Roundtrip persistence (preserving old files missing new fields via #[serde(default)])
        let tmp = std::env::temp_dir().join(format!("lvz_notify_cfg_{}", uuid::Uuid::new_v4()));
        s.enabled = true;
        s.direct_messages = false;
        s.show_preview = false;
        s.toggle_conv_muted("u_quiet");
        s.save_to_dir(&tmp);
        let loaded = NotificationSettings::load_from_dir(&tmp);
        assert_eq!(loaded, s);

        // Corrupt JSON gracefully falls back to default
        std::fs::write(tmp.join(NOTIFICATION_SETTINGS_FILE), b"{not-valid-json").unwrap();
        assert_eq!(NotificationSettings::load_from_dir(&tmp), NotificationSettings::default());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
