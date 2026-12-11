//! Build-provenance constants extracted from Zalo Desktop build `26.11.20.3672`.
//! Source files inspected:
//! - `main-dist/main.js` (`ZPC_SECRET_VALUES`)
//! - `pc-dist/lazy/default-login-main-startup-shared-worker.f27d4457776472de5051.js`
#![allow(dead_code)]

pub const ZALO_BUILD_PROVENANCE: &str = "Zalo-26.11.20.3672";

/// Verified desktop API version & type (`main.js` / `default-login-main-startup-shared-worker`).
pub const API_VERSION: u32 = 698;
pub const API_TYPE: u32 = 30;

/// Primary auth/login domain and service fallbacks.
pub const AUTH_DOMAIN: &str = "https://wpa.chat.zalo.me";
pub const DEFAULT_CHAT_DOMAIN: &str = "https://tt-chat1-wpa.chat.zalo.me";
pub const DEFAULT_GROUP_DOMAIN: &str = "https://tt-group-wpa.chat.zalo.me";
pub const DEFAULT_PROFILE_DOMAIN: &str = "https://tt-profile-wpa.chat.zalo.me";
pub const DEFAULT_FRIEND_DOMAIN: &str = "https://tt-friend-wpa.chat.zalo.me";
pub const DEFAULT_CONVERSATION_DOMAIN: &str = "https://tt-convers-wpa.chat.zalo.me";
pub const DEFAULT_GROUP_CLOUD_DOMAIN: &str = "https://tt-group-cm-wpa.chat.zalo.me";
pub const DEFAULT_FILE_DOMAIN: &str = "https://files-wpa.chat.zalo.me";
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
    "LVZ/0.12.0 (Native Windows Desktop Client; +https://github.com/xomno01/LVZ)";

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
