//! Build-provenance constants extracted from Zalo Desktop build `26.11.20.3672`.
//! Source files inspected:
//! - `main-dist/main.js` (`ZPC_SECRET_VALUES`)
//! - `pc-dist/lazy/default-login-main-startup-shared-worker.f27d4457776472de5051.js`
#![allow(dead_code)]

pub const ZALO_BUILD_PROVENANCE: &str = "Zalo-26.11.20.3672";

/// Verified desktop API version & type (`main.js` / `default-login-main-startup-shared-worker`).
pub const API_VERSION: u32 = 698;
pub const API_TYPE_WEB: u32 = 30;
pub const API_TYPE_PC_WIN: u32 = 24;
pub const API_TYPE: u32 = API_TYPE_WEB;

const LOGIN_MODE_FILE_NAME: &str = "login_mode.txt";

/// Selectable Zalo protocol client identity per profile:
/// - `Web` (`zpw_type=30`): matches Zalo Web / default shared-worker (`API_TYPE_WEB`).
/// - `DesktopApp` (`zpw_type=24`): matches Zalo PC Windows desktop app (`WIN_CLIENT_TYPE = 24`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoginClientMode {
    #[default]
    Web,
    DesktopApp,
}

impl LoginClientMode {
    pub const fn api_type(self) -> u32 {
        match self {
            LoginClientMode::Web => API_TYPE_WEB,
            LoginClientMode::DesktopApp => API_TYPE_PC_WIN,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            LoginClientMode::Web => "web",
            LoginClientMode::DesktopApp => "app",
        }
    }

    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "app" | "pc" | "desktop" | "desktop_app" | "24" => LoginClientMode::DesktopApp,
            _ => LoginClientMode::Web,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            LoginClientMode::Web => "Zalo Web (30)",
            LoginClientMode::DesktopApp => "Zalo PC App (24)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            LoginClientMode::Web => "Web (30)",
            LoginClientMode::DesktopApp => "App PC (24)",
        }
    }

    pub const fn hint(self) -> &'static str {
        match self {
            LoginClientMode::Web => {
                "Chạy song song được với app Zalo PC chính chủ (thay phiên Zalo Web trình duyệt)."
            }
            LoginClientMode::DesktopApp => {
                "Hiện thiết bị Zalo PC Windows trên điện thoại, không đá Zalo Web (sẽ đá app Zalo PC chính chủ nếu mở cùng lúc)."
            }
        }
    }

    pub fn load_from_dir(dir: &std::path::Path) -> Self {
        std::fs::read_to_string(dir.join(LOGIN_MODE_FILE_NAME))
            .map(|s| Self::from_id(&s))
            .unwrap_or(LoginClientMode::Web)
    }

    pub fn save_to_dir(self, dir: &std::path::Path) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(LOGIN_MODE_FILE_NAME), self.id());
    }

    pub fn load_saved() -> Self {
        Self::load_from_dir(&crate::storage::Storage::data_dir())
    }

    pub fn save(self) {
        self.save_to_dir(&crate::storage::Storage::data_dir());
    }
}

/// Primary auth/login domain and service fallbacks.
pub const AUTH_DOMAIN: &str = "https://wpa.chat.zalo.me";
pub const DEFAULT_CHAT_DOMAIN: &str = "https://tt-chat1-wpa.chat.zalo.me";
pub const DEFAULT_GROUP_DOMAIN: &str = "https://tt-group-wpa.chat.zalo.me";
pub const DEFAULT_PROFILE_DOMAIN: &str = "https://tt-profile-wpa.chat.zalo.me";
pub const DEFAULT_FRIEND_DOMAIN: &str = "https://tt-friend-wpa.chat.zalo.me";
pub const DEFAULT_CONVERSATION_DOMAIN: &str = "https://tt-convers-wpa.chat.zalo.me";
pub const DEFAULT_GROUP_BOARD_DOMAIN: &str = "https://groupboard-wpa.api.zalo.me";
pub const DEFAULT_GROUP_CLOUD_DOMAIN: &str = "https://tt-group-cm-wpa.chat.zalo.me";
pub const DEFAULT_FILE_DOMAIN: &str = "https://tt-files-wpa.chat.zalo.me";
pub const DEFAULT_MEDIA_STORE_DOMAIN: &str = "https://tt-files-wpa.chat.zalo.me";
pub const DEFAULT_MEDIA_STORE_SEND2ME_DOMAIN: &str = "https://tt-files-wpa.chat.zalo.me";
pub const DEFAULT_LABEL_DOMAIN: &str = "https://tt-convers-wpa.chat.zalo.me";
pub const DEFAULT_REACTION_DOMAIN: &str = "https://tt-reaction-wpa.chat.zalo.me";
pub const DEFAULT_STICKER_DOMAIN: &str = "https://tt-sticker-wpa.chat.zalo.me";
pub const DEFAULT_VOICE_CALL_DOMAIN: &str = "https://voicecall-wpa.chat.zalo.me";

/// Verified 16-byte AES-128-CBC key (`ZPC_SECRET_VALUES.callV2TransportAesKey`)
/// used to encrypt/decrypt `call-v2` Named Pipe payloads with `ZaloCall.exe`.
pub const CALL_V2_TRANSPORT_AES_KEY_B64: &str = "yjAF9oqMWl6XfXYJn9mA7w==";

/// Verified 32-byte ASCII AES-256-CBC key (`ZPC_SECRET_VALUES.paramCipherKey`)
/// used to derive `zcid` for login/QR requests (`ParamsEncryptor`).
pub const PARAM_CIPHER_KEY: &str = "3FC4F0D2AB50057BCE0D90D9187A22B1";

/// Signkey salt prefix (`getSignKey`: MD5("zsecure" + apiName + sortedValues)).
pub const SIGNKEY_PREFIX: &str = "zsecure";

pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) ZaloPC/26.11.20 Chrome/150.0.0.0 Safari/537.36";

pub const LVZ_PUBLIC_USER_AGENT: &str =
    "LVZ/0.16.3 (Native Windows Desktop Client; +https://github.com/xomno01/LVZ)";

/// Default blocked executable/script extensions (`unsupportFile` in Zalo 26.11.20.3672 + live `getServerInfo`).
pub const ZALO_UNSUPPORTED_FILE_EXTS: &[&str] = &[
    "exe", "cmd", "bat", "com", "lnk", "vbs", "msi", "vb", "ws", "wsf", "scf", "scr", "pif",
    "chm",
];

/// Verified WebSocket command IDs (`L.k` in `default-login-main-startup-shared-worker`).
pub mod ws_cmd {
    pub const AUTHEN: u16 = 1;
    pub const PING: u16 = 2;
    pub const PING_ACTIVE: u16 = 4;

    pub const PUSH_MSG_1_1: u16 = 501;
    pub const PUSH_STATUS_1_1: u16 = 502;
    pub const CLEAR_UNREADS_1_1: u16 = 504;

    pub const PUSH_MSG_GROUP: u16 = 521;
    pub const PUSH_STATUS_GROUP: u16 = 522;
    pub const CLEAR_UNREADS_GROUP: u16 = 524;

    pub const VERIFY_MSG: u16 = 532;
    pub const HAS_MSG: u16 = 533;
    pub const PUSH_MISS_MSG: u16 = 534;
    pub const GET_MSG: u16 = 570;
    pub const PRELOAD: u16 = 571;
    pub const GET_LAST_DELIVER_SEEN: u16 = 577;

    /// Queues whose offline pull does not use persistent sequential cursor IDs (`none_ids_queue`).
    pub const NONE_IDS_QUEUES: &[u16] = &[518, 519];

    pub const CTRL_TESTING: u16 = 600;
    pub const CTRL_PUSH_CTRL: u16 = 601;
    pub const CTRL_ACTION: u16 = 602;
    pub const CTRL_PULL_CTRL: u16 = 603;
    pub const CTRL_PULL_VOIP: u16 = 604;
    pub const CTRL_PULL_REACT: u16 = 610;
    pub const CTRL_PULL_REACT_BIG_GR: u16 = 611;
    pub const CTRL_PUSH_REACT: u16 = 612;
    pub const CTRL_PUSH_CLEAR_REACT: u16 = 613;
}

/// Verified WebSocket sub-commands (`L.m`).
pub mod ws_sub {
    pub const KEEP_CONNECTION: u8 = 1;
    pub const KEEP_ACTIVE: u8 = 2;
}

/// Verified WebSocket envelope encryption modes (`H=0, V=1, j=2, G=3`).
pub mod ws_enc {
    pub const PLAIN: u8 = 0;
    pub const BASE64_INFLATE: u8 = 1;
    pub const AES_GCM_INFLATE: u8 = 2;
    pub const AES_GCM_PLAIN: u8 = 3;
}

/// Verified board/pinned-topic types (`TEXT_TOPIC=0, LINK_TOPIC=1, MSG_TOPIC=2, POLL_TOPIC=3, REMINDER_TOPIC=4`).
pub mod board_topic_type {
    pub const TEXT: i32 = 0;
    pub const LINK: i32 = 1;
    pub const MESSAGE: i32 = 2;
    pub const POLL: i32 = 3;
    pub const REMINDER: i32 = 4;
}

/// Verified `CLI_MSG_TYPE_*` numbers used inside pinned topic `params.msg_type`.
pub mod cli_msg_type {
    pub const TEXT: i32 = 1;
    pub const VOICE: i32 = 31;
    pub const PHOTO: i32 = 32;
    pub const STICKER: i32 = 36;
    pub const DOODLE: i32 = 37;
    pub const CONTACT: i32 = 38;
    pub const LINK: i32 = 40;
    pub const LOCATION: i32 = 43;
    pub const VIDEO: i32 = 44;
    pub const FILE: i32 = 46;
    pub const GIF: i32 = 49;
}

#[cfg(test)]
mod tests {
    use super::{LoginClientMode, API_TYPE_PC_WIN, API_TYPE_WEB};

    #[test]
    fn login_client_mode_roundtrip_and_persistence() {
        assert_eq!(LoginClientMode::default(), LoginClientMode::Web);
        assert_eq!(LoginClientMode::Web.api_type(), API_TYPE_WEB);
        assert_eq!(LoginClientMode::DesktopApp.api_type(), API_TYPE_PC_WIN);

        assert_eq!(LoginClientMode::from_id("app"), LoginClientMode::DesktopApp);
        assert_eq!(LoginClientMode::from_id("24"), LoginClientMode::DesktopApp);
        assert_eq!(LoginClientMode::from_id("PC"), LoginClientMode::DesktopApp);
        assert_eq!(LoginClientMode::from_id("web"), LoginClientMode::Web);
        assert_eq!(LoginClientMode::from_id("unknown"), LoginClientMode::Web);

        let dir = std::env::temp_dir().join(format!(
            "lvz_login_mode_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        assert_eq!(LoginClientMode::load_from_dir(&dir), LoginClientMode::Web);
        LoginClientMode::DesktopApp.save_to_dir(&dir);
        assert_eq!(
            LoginClientMode::load_from_dir(&dir),
            LoginClientMode::DesktopApp
        );
        LoginClientMode::Web.save_to_dir(&dir);
        assert_eq!(LoginClientMode::load_from_dir(&dir), LoginClientMode::Web);
    }
}
