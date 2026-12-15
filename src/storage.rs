//! Minimal SQLite local cache (`data/zalo_native.db`) with safe non-destructive schema migrations.

use crate::models::{
    AiCitation, AiMessageRecord, ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope,
    PinnedMessage, SearchHit,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rusqlite::{params, types::ValueRef, Connection};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Canonicalizes a conversation ID (`"u<>=6 digits>"` -> `"<>=6 digits>"` for 1-1; `"g<digits>"` for group).
/// Preserves short synthetic test IDs like `"u1"` / `"u77"`.
pub fn canonical_conv_id(raw: &str, is_group: bool) -> String {
    let t = raw.trim();
    if t.is_empty() || t == "0" {
        return String::new();
    }
    if is_group {
        let clean = t.trim_start_matches('g').trim();
        if clean.is_empty() || clean == "0" {
            String::new()
        } else {
            format!("g{clean}")
        }
    } else if let Some(rest) = t.strip_prefix('u') {
        if rest.len() >= 6 && rest.chars().all(|c| c.is_ascii_digit()) {
            rest.to_string()
        } else {
            t.to_string()
        }
    } else {
        t.to_string()
    }
}

fn conv_id_variants(conv_id: &str) -> (String, Option<String>) {
    let t = conv_id.trim();
    if t.len() >= 6 && t.chars().all(|c| c.is_ascii_digit()) {
        return (t.to_string(), Some(format!("u{t}")));
    }
    if let Some(rest) = t.strip_prefix('u') {
        if rest.len() >= 6 && rest.chars().all(|c| c.is_ascii_digit()) {
            return (rest.to_string(), Some(t.to_string()));
        }
    }
    (t.to_string(), None)
}

#[inline]
fn is_combining_mark(c: char) -> bool {
    matches!(
        c as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0xFE20..=0xFE2F
    )
}

fn fold_vn_char(c: char) -> char {
    match c {
        'a' | 'A' | 'à' | 'À' | 'á' | 'Á' | 'ạ' | 'Ạ' | 'ả' | 'Ả' | 'ã' | 'Ã' | 'â' | 'Â'
        | 'ầ' | 'Ầ' | 'ấ' | 'Ấ' | 'ậ' | 'Ậ' | 'ẩ' | 'Ẩ' | 'ẫ' | 'Ẫ' | 'ă' | 'Ă' | 'ằ'
        | 'Ằ' | 'ắ' | 'Ắ' | 'ặ' | 'Ặ' | 'ẳ' | 'Ẳ' | 'ẵ' | 'Ẵ' | 'ä' | 'Ä' | 'å' | 'Å' => 'a',
        'e' | 'E' | 'è' | 'È' | 'é' | 'É' | 'ẹ' | 'Ẹ' | 'ẻ' | 'Ẻ' | 'ẽ' | 'Ẽ' | 'ê' | 'Ê'
        | 'ề' | 'Ề' | 'ế' | 'Ế' | 'ệ' | 'Ệ' | 'ể' | 'Ể' | 'ễ' | 'Ễ' | 'ë' | 'Ë' => 'e',
        'i' | 'I' | 'ì' | 'Ì' | 'í' | 'Í' | 'ị' | 'Ị' | 'ỉ' | 'Ỉ' | 'ĩ' | 'Ĩ' | 'ï' | 'Ï'
        | 'î' | 'Î' => 'i',
        'o' | 'O' | 'ò' | 'Ò' | 'ó' | 'Ó' | 'ọ' | 'Ọ' | 'ỏ' | 'Ỏ' | 'õ' | 'Õ' | 'ô' | 'Ô'
        | 'ồ' | 'Ồ' | 'ố' | 'Ố' | 'ộ' | 'Ộ' | 'ổ' | 'Ổ' | 'ỗ' | 'Ỗ' | 'ơ' | 'Ơ' | 'ờ'
        | 'Ờ' | 'ớ' | 'Ớ' | 'ợ' | 'Ợ' | 'ở' | 'Ở' | 'ỡ' | 'Ỡ' | 'ö' | 'Ö' | 'ø' | 'Ø' => 'o',
        'u' | 'U' | 'ù' | 'Ù' | 'ú' | 'Ú' | 'ụ' | 'Ụ' | 'ủ' | 'Ủ' | 'ũ' | 'Ũ' | 'ư' | 'Ư'
        | 'ừ' | 'Ừ' | 'ứ' | 'Ứ' | 'ự' | 'Ự' | 'ử' | 'Ử' | 'ữ' | 'Ữ' | 'ü' | 'Ü' | 'û' | 'Û' => 'u',
        'y' | 'Y' | 'ỳ' | 'Ỳ' | 'ý' | 'Ý' | 'ỵ' | 'Ỵ' | 'ỷ' | 'Ỷ' | 'ỹ' | 'Ỹ' | 'ÿ' | 'Ÿ' => 'y',
        'd' | 'D' | 'đ' | 'Đ' => 'd',
        'c' | 'C' | 'ç' | 'Ç' => 'c',
        'n' | 'N' | 'ñ' | 'Ñ' => 'n',
        _ => c,
    }
}

pub fn fold_vietnamese_ascii_lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if is_combining_mark(c) {
            continue;
        }
        let f = fold_vn_char(c);
        if f.is_ascii() {
            out.push(f.to_ascii_lowercase());
        } else {
            for lc in f.to_lowercase() {
                if !is_combining_mark(lc) {
                    out.push(fold_vn_char(lc));
                }
            }
        }
    }
    out
}

fn decompose_vn_base_lower(c: char) -> Option<(char, u8, u8)> {
    // shape: 0=plain, 1=circumflex(^), 2=breve(u), 3=horn(+); tone: 0=none, 1=grave, 2=acute, 3=hook, 4=tilde, 5=dot
    Some(match c {
        'a' => ('a', 0, 0), 'à' => ('a', 0, 1), 'á' => ('a', 0, 2), 'ả' => ('a', 0, 3), 'ã' => ('a', 0, 4), 'ạ' => ('a', 0, 5),
        'â' => ('a', 1, 0), 'ầ' => ('a', 1, 1), 'ấ' => ('a', 1, 2), 'ẩ' => ('a', 1, 3), 'ẫ' => ('a', 1, 4), 'ậ' => ('a', 1, 5),
        'ă' => ('a', 2, 0), 'ằ' => ('a', 2, 1), 'ắ' => ('a', 2, 2), 'ẳ' => ('a', 2, 3), 'ẵ' => ('a', 2, 4), 'ặ' => ('a', 2, 5),
        'e' => ('e', 0, 0), 'è' => ('e', 0, 1), 'é' => ('e', 0, 2), 'ẻ' => ('e', 0, 3), 'ẽ' => ('e', 0, 4), 'ẹ' => ('e', 0, 5),
        'ê' => ('e', 1, 0), 'ề' => ('e', 1, 1), 'ế' => ('e', 1, 2), 'ể' => ('e', 1, 3), 'ễ' => ('e', 1, 4), 'ệ' => ('e', 1, 5),
        'i' => ('i', 0, 0), 'ì' => ('i', 0, 1), 'í' => ('i', 0, 2), 'ỉ' => ('i', 0, 3), 'ĩ' => ('i', 0, 4), 'ị' => ('i', 0, 5),
        'o' => ('o', 0, 0), 'ò' => ('o', 0, 1), 'ó' => ('o', 0, 2), 'ỏ' => ('o', 0, 3), 'õ' => ('o', 0, 4), 'ọ' => ('o', 0, 5),
        'ô' => ('o', 1, 0), 'ồ' => ('o', 1, 1), 'ố' => ('o', 1, 2), 'ổ' => ('o', 1, 3), 'ỗ' => ('o', 1, 4), 'ộ' => ('o', 1, 5),
        'ơ' => ('o', 3, 0), 'ờ' => ('o', 3, 1), 'ớ' => ('o', 3, 2), 'ở' => ('o', 3, 3), 'ỡ' => ('o', 3, 4), 'ợ' => ('o', 3, 5),
        'u' => ('u', 0, 0), 'ù' => ('u', 0, 1), 'ú' => ('u', 0, 2), 'ủ' => ('u', 0, 3), 'ũ' => ('u', 0, 4), 'ụ' => ('u', 0, 5),
        'ư' => ('u', 3, 0), 'ừ' => ('u', 3, 1), 'ứ' => ('u', 3, 2), 'ử' => ('u', 3, 3), 'ữ' => ('u', 3, 4), 'ự' => ('u', 3, 5),
        'y' => ('y', 0, 0), 'ỳ' => ('y', 0, 1), 'ý' => ('y', 0, 2), 'ỷ' => ('y', 0, 3), 'ỹ' => ('y', 0, 4), 'ỵ' => ('y', 0, 5),
        _ => return None,
    })
}

fn compose_vn_lower(base: char, shape: u8, tone: u8) -> Option<char> {
    let idx = tone as usize;
    let table: &[char; 6] = match (base, shape) {
        ('a', 0) => &['a', 'à', 'á', 'ả', 'ã', 'ạ'],
        ('a', 1) => &['â', 'ầ', 'ấ', 'ẩ', 'ẫ', 'ậ'],
        ('a', 2) => &['ă', 'ằ', 'ắ', 'ẳ', 'ẵ', 'ặ'],
        ('e', 0) => &['e', 'è', 'é', 'ẻ', 'ẽ', 'ẹ'],
        ('e', 1) => &['ê', 'ề', 'ế', 'ể', 'ễ', 'ệ'],
        ('i', 0) => &['i', 'ì', 'í', 'ỉ', 'ĩ', 'ị'],
        ('o', 0) => &['o', 'ò', 'ó', 'ỏ', 'õ', 'ọ'],
        ('o', 1) => &['ô', 'ồ', 'ố', 'ổ', 'ỗ', 'ộ'],
        ('o', 3) => &['ơ', 'ờ', 'ớ', 'ở', 'ỡ', 'ợ'],
        ('u', 0) => &['u', 'ù', 'ú', 'ủ', 'ũ', 'ụ'],
        ('u', 3) => &['ư', 'ừ', 'ứ', 'ử', 'ữ', 'ự'],
        ('y', 0) => &['y', 'ỳ', 'ý', 'ỷ', 'ỹ', 'ỳ'], // corrected below
        _ => return None,
    };
    if base == 'y' && shape == 0 && idx == 5 {
        return Some('ỵ');
    }
    table.get(idx).copied()
}

pub fn normalize_vietnamese_nfc_lower(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut chars = lower.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some((base, mut shape, mut tone)) = decompose_vn_base_lower(c) {
            while let Some(&next) = chars.peek() {
                match next {
                    '\u{0302}' => { shape = 1; chars.next(); }
                    '\u{0306}' => { shape = 2; chars.next(); }
                    '\u{031B}' => { shape = 3; chars.next(); }
                    '\u{0300}' => { tone = 1; chars.next(); }
                    '\u{0301}' => { tone = 2; chars.next(); }
                    '\u{0309}' => { tone = 3; chars.next(); }
                    '\u{0303}' => { tone = 4; chars.next(); }
                    '\u{0323}' => { tone = 5; chars.next(); }
                    _ => break,
                }
            }
            if let Some(comp) = compose_vn_lower(base, shape, tone) {
                out.push(comp);
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower_ascii: &str) -> bool {
    let nb = needle_lower_ascii.as_bytes();
    if nb.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(nb.len())
        .any(|w| w.eq_ignore_ascii_case(nb))
}

struct TextQueryMatcher {
    q_nfc: String,
    q_fold: String,
    has_diacritics: bool,
}

impl TextQueryMatcher {
    fn new(raw_query: &str) -> Self {
        let trimmed = raw_query.trim();
        let q_nfc = normalize_vietnamese_nfc_lower(trimmed);
        let q_fold = fold_vietnamese_ascii_lower(trimmed);
        let has_diacritics = q_nfc != q_fold;
        Self {
            q_nfc,
            q_fold,
            has_diacritics,
        }
    }

    fn is_empty(&self) -> bool {
        self.q_fold.is_empty()
    }

    fn matches(&self, text: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        if text.is_empty() {
            return false;
        }
        if !self.has_diacritics {
            if text.is_ascii() && self.q_fold.is_ascii() {
                return contains_ascii_ignore_case(text, &self.q_fold);
            }
            fold_vietnamese_ascii_lower(text).contains(&self.q_fold)
        } else {
            normalize_vietnamese_nfc_lower(text).contains(&self.q_nfc)
        }
    }
}

fn json_value_matches(v: &Value, matcher: &TextQueryMatcher) -> bool {
    match v {
        Value::String(s) => {
            if s.trim_start().starts_with('{') {
                if let Ok(inner) = serde_json::from_str::<Value>(s.trim()) {
                    if json_value_matches(&inner, matcher) {
                        return true;
                    }
                }
            }
            matcher.matches(s)
        }
        Value::Array(arr) => arr.iter().any(|x| json_value_matches(x, matcher)),
        Value::Object(map) => map.values().any(|x| json_value_matches(x, matcher)),
        _ => false,
    }
}

fn content_matches_query(content: &str, matcher: &TextQueryMatcher) -> bool {
    if matcher.matches(content) {
        return true;
    }
    if content.trim_start().starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(content.trim()) {
            return json_value_matches(&v, matcher);
        }
    }
    false
}

fn row_ref_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> &'a str {
    match row.get_ref(idx) {
        Ok(ValueRef::Text(b)) => std::str::from_utf8(b).unwrap_or(""),
        _ => "",
    }
}

#[derive(Debug, Clone, Default)]
pub struct DbRepairStats {
    pub merged_convs: usize,
    pub merged_u_prefix_msgs: usize,
    pub rescued_orphan_convs: usize,
    pub repaired_payloads: usize,
    pub backfilled_senders: usize,
    pub deduped_msgs: usize,
    pub cleaned_bad_thumbs: usize,
}

const DPAPI_KV_PREFIX: &str = "dpapi:";
pub const KV_PIN_LOCK: &str = "pin_lock_dpapi_v1";
const REPAIR_SCHEMA_VERSION_KEY: &str = "repair_schema_version";
const CURRENT_REPAIR_SCHEMA_VERSION: &str = "2";

/// Compares two Zalo server message IDs numerically when possible, treating empty/`"0"` as smallest.
pub fn compare_zalo_msg_id(a: &str, b: &str) -> Ordering {
    let ta = a.trim();
    let tb = b.trim();
    let a_empty = ta.is_empty() || ta == "0";
    let b_empty = tb.is_empty() || tb == "0";
    match (a_empty, b_empty) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (false, false) => {}
    }
    match (ta.parse::<u64>(), tb.parse::<u64>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        _ => ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)),
    }
}

pub fn sanitize_profile_name(raw: &str) -> Option<String> {
    let folded = fold_vietnamese_ascii_lower(raw.trim());
    let clean: String = folded
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
        .take(32)
        .collect();
    if clean.is_empty()
        || clean.starts_with('-')
        || clean == "default"
        || crate::url_guard::is_windows_reserved_name(&clean)
    {
        None
    } else {
        Some(clean)
    }
}

fn resolve_active_profile_from<I, S>(args: I, env_profile: Option<&str>) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cli_profile_seen = false;
    let mut cli_profile: Option<String> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let a = arg.as_ref();
        if a == "--profile" {
            cli_profile_seen = true;
            cli_profile = iter.next().and_then(|v| sanitize_profile_name(v.as_ref()));
        } else if let Some(val) = a.strip_prefix("--profile=") {
            cli_profile_seen = true;
            cli_profile = sanitize_profile_name(val);
        }
    }
    if cli_profile_seen {
        return cli_profile;
    }
    env_profile.and_then(sanitize_profile_name)
}

pub struct Storage {
    conn: Connection,
    read_only: bool,
}

impl Drop for Storage {
    fn drop(&mut self) {
        if !self.read_only {
            self.checkpoint_wal();
        }
    }
}

impl Storage {
    pub fn active_profile() -> Option<String> {
        let env_val = std::env::var("LVZ_PROFILE").ok();
        resolve_active_profile_from(std::env::args().skip(1), env_val.as_deref())
    }

    pub fn root_data_dir() -> PathBuf {
        let base_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        base_dir.join("data")
    }

    pub fn data_dir_for_profile(root_data: &Path, profile: Option<&str>) -> PathBuf {
        match profile.and_then(sanitize_profile_name) {
            Some(p) => root_data.join("profiles").join(p),
            None => root_data.to_path_buf(),
        }
    }

    pub fn data_dir() -> PathBuf {
        let root = Self::root_data_dir();
        let active = Self::active_profile();
        Self::data_dir_for_profile(&root, active.as_deref())
    }

    pub fn list_profiles() -> Vec<String> {
        let profiles_dir = Self::root_data_dir().join("profiles");
        let mut names = BTreeSet::new();
        if let Ok(rd) = std::fs::read_dir(profiles_dir) {
            for entry in rd.flatten() {
                if entry.path().is_dir() {
                    if let Some(raw) = entry.file_name().to_str() {
                        if let Some(clean) = sanitize_profile_name(raw) {
                            names.insert(clean);
                        }
                    }
                }
            }
        }
        names.into_iter().collect()
    }

    #[allow(dead_code)]
    pub fn next_profile_name() -> String {
        let mut used: BTreeSet<String> = Self::list_profiles()
            .into_iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        if let Some(cur) = Self::active_profile() {
            used.insert(cur.to_ascii_lowercase());
        }
        for n in 2..1000 {
            let candidate = format!("acc{n}");
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        "acc999".to_string()
    }

    pub fn db_path() -> PathBuf {
        Self::data_dir().join("zalo_native.db")
    }

    pub fn open_default() -> Result<Self, String> {
        let data_dir = Self::data_dir();
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("create data dir: {e}"))?;
        let db_path = Self::db_path();
        let conn = Connection::open(&db_path).map_err(|e| format!("open sqlite: {e}"))?;
        let mut s = Self {
            conn,
            read_only: false,
        };
        s.init_schema()?;
        s.repair_and_migrate_db();
        s.shrink_memory();
        Ok(s)
    }

    /// Opens a dedicated read-only SQLite handle to the active profile DB (`PRAGMA query_only = ON`)
    /// so heavy read queries (search, media drawer) do not contend on the primary write `Mutex<Storage>`.
    #[allow(dead_code)]
    pub fn open_read_only() -> Result<Self, String> {
        Self::open_read_only_at(&Self::db_path())
    }

    #[allow(dead_code)]
    pub fn open_read_only_at(db_path: &Path) -> Result<Self, String> {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(db_path, flags)
            .map_err(|e| format!("open sqlite read-only: {e}"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| format!("set busy_timeout: {e}"))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -4000;")
            .map_err(|e| format!("init read-only pragmas: {e}"))?;
        Ok(Self {
            conn,
            read_only: true,
        })
    }

    #[cfg(test)]
    pub fn open_at(db_path: &Path) -> Result<Self, String> {
        let conn = Connection::open(db_path).map_err(|e| format!("open sqlite: {e}"))?;
        let s = Self {
            conn,
            read_only: false,
        };
        s.init_schema()?;
        Ok(s)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open memory sqlite: {e}"))?;
        let s = Self {
            conn,
            read_only: false,
        };
        s.init_schema()?;
        Ok(s)
    }

    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    /// Flushes and truncates the SQLite WAL file back into the main database when writable.
    pub fn checkpoint_wal(&self) {
        if self.read_only {
            return;
        }
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    fn init_schema(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA busy_timeout = 5000;
                PRAGMA cache_size = -4000;
                PRAGMA wal_autocheckpoint = 1000;
                CREATE TABLE IF NOT EXISTS kv (
                    k TEXT PRIMARY KEY,
                    v TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS user_profiles (
                    uid TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    avatar_url TEXT NOT NULL DEFAULT ''
                );
                CREATE TABLE IF NOT EXISTS conversations (
                    id TEXT PRIMARY KEY,
                    peer_id TEXT NOT NULL,
                    name TEXT NOT NULL,
                    is_group INTEGER NOT NULL,
                    is_pinned INTEGER NOT NULL DEFAULT 0,
                    last_message TEXT NOT NULL,
                    last_ts INTEGER NOT NULL,
                    unread_count INTEGER NOT NULL DEFAULT 0,
                    avatar_url TEXT NOT NULL DEFAULT '',
                    last_seen_msg_id TEXT NOT NULL DEFAULT '',
                    manual_unread INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS messages (
                    msg_id TEXT NOT NULL,
                    cli_msg_id TEXT NOT NULL DEFAULT '',
                    conv_id TEXT NOT NULL,
                    sender_id TEXT NOT NULL,
                    sender_name TEXT NOT NULL,
                    content TEXT NOT NULL,
                    thumb_url TEXT NOT NULL DEFAULT '',
                    file_url TEXT NOT NULL DEFAULT '',
                    quote_preview TEXT NOT NULL DEFAULT '',
                    reactions TEXT NOT NULL DEFAULT '',
                    timestamp_ms INTEGER NOT NULL,
                    is_self INTEGER NOT NULL,
                    msg_type TEXT NOT NULL DEFAULT 'webchat',
                    PRIMARY KEY (conv_id, msg_id)
                );
                CREATE INDEX IF NOT EXISTS idx_msg_conv_ts ON messages(conv_id, timestamp_ms);
                CREATE INDEX IF NOT EXISTS idx_msg_conv_sender ON messages(conv_id, sender_id);
                CREATE INDEX IF NOT EXISTS idx_msg_conv_type_ts ON messages(conv_id, msg_type, timestamp_ms);
                CREATE TABLE IF NOT EXISTS ai_messages (
                    id TEXT PRIMARY KEY,
                    role TEXT NOT NULL,
                    mode TEXT NOT NULL,
                    content TEXT NOT NULL,
                    attachment_name TEXT NOT NULL DEFAULT '',
                    attachment_path TEXT NOT NULL DEFAULT '',
                    image_path TEXT NOT NULL DEFAULT '',
                    file_path TEXT NOT NULL DEFAULT '',
                    file_name TEXT NOT NULL DEFAULT '',
                    file_size INTEGER NOT NULL DEFAULT 0,
                    citations_json TEXT NOT NULL DEFAULT '[]',
                    timestamp_ms INTEGER NOT NULL,
                    is_error INTEGER NOT NULL DEFAULT 0
                );
                CREATE INDEX IF NOT EXISTS idx_ai_messages_ts ON ai_messages(timestamp_ms ASC);
                CREATE TABLE IF NOT EXISTS pinned_messages (
                    conv_id TEXT NOT NULL,
                    topic_id TEXT NOT NULL,
                    topic_type INTEGER NOT NULL,
                    msg_id TEXT NOT NULL DEFAULT '',
                    cli_msg_id TEXT NOT NULL DEFAULT '',
                    sender_id TEXT NOT NULL DEFAULT '',
                    sender_name TEXT NOT NULL DEFAULT '',
                    preview TEXT NOT NULL DEFAULT '',
                    thumb_url TEXT NOT NULL DEFAULT '',
                    href TEXT NOT NULL DEFAULT '',
                    create_time_ms INTEGER NOT NULL DEFAULT 0,
                    msg_timestamp_ms INTEGER NOT NULL DEFAULT 0,
                    board_version INTEGER NOT NULL DEFAULT 0,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (conv_id, topic_id, topic_type)
                );
                CREATE INDEX IF NOT EXISTS idx_pinned_msgs_conv ON pinned_messages(conv_id, sort_order ASC);
                ",
            )
            .map_err(|e| format!("init schema: {e}"))?;

        for stmt in [
            "ALTER TABLE conversations ADD COLUMN is_pinned INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE conversations ADD COLUMN last_seen_msg_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE conversations ADD COLUMN manual_unread INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE messages ADD COLUMN thumb_url TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN cli_msg_id TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN file_url TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN quote_preview TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN reactions TEXT NOT NULL DEFAULT ''",
        ] {
            let _ = self.conn.execute(stmt, []);
        }
        for idx_stmt in [
            "CREATE INDEX IF NOT EXISTS idx_msg_conv_type_ts ON messages(conv_id, msg_type, timestamp_ms)",
            "CREATE INDEX IF NOT EXISTS idx_msg_conv_cli ON messages(conv_id, cli_msg_id)",
            "CREATE INDEX IF NOT EXISTS idx_messages_conv_ts ON messages(conv_id, timestamp_ms DESC, msg_id DESC)",
            "CREATE INDEX IF NOT EXISTS idx_messages_conv_cli ON messages(conv_id, cli_msg_id)",
            "CREATE INDEX IF NOT EXISTS idx_messages_local_cli ON messages(conv_id, cli_msg_id) WHERE msg_id LIKE 'local-%'",
            "CREATE INDEX IF NOT EXISTS idx_messages_ts ON messages(timestamp_ms DESC)",
            "CREATE INDEX IF NOT EXISTS idx_messages_missing_sender ON messages(sender_id) WHERE is_self = 0 AND sender_name = ''",
        ] {
            let _ = self.conn.execute(idx_stmt, []);
        }
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> Option<String> {
        let raw: String = self
            .conn
            .query_row("SELECT v FROM kv WHERE k = ?1", params![key], |row| row.get(0))
            .ok()?;
        let is_secret = matches!(key, "zpw_sek" | "ai_api_key");
        if is_secret && !raw.is_empty() {
            if let Some(b64_blob) = raw.strip_prefix(DPAPI_KV_PREFIX) {
                let blob = B64.decode(b64_blob.trim()).ok()?;
                let plain = crate::win_native::dpapi_unprotect(&blob).ok()?;
                return String::from_utf8(plain).ok();
            }
            // Legacy plaintext token: transparently migrate to DPAPI on read so existing accounts
            // stay logged in seamlessly.
            if !self.read_only {
                let _ = self.set_kv(key, &raw);
            }
        }
        Some(raw)
    }

    pub fn set_kv(&self, key: &str, val: &str) -> Result<(), String> {
        let is_secret = matches!(key, "zpw_sek" | "ai_api_key");
        let stored = if is_secret && !val.is_empty() {
            let protected = crate::win_native::dpapi_protect(val.as_bytes())
                .map_err(|e| format!("set_kv dpapi_protect: {e}"))?;
            format!("{DPAPI_KV_PREFIX}{}", B64.encode(protected))
        } else {
            val.to_string()
        };
        self.conn
            .execute(
                "INSERT INTO kv(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![key, stored],
            )
            .map_err(|e| format!("set_kv: {e}"))?;
        Ok(())
    }

    pub fn remove_kv(&self, key: &str) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM kv WHERE k = ?1", params![key])
            .map_err(|e| format!("remove_kv: {e}"))?;
        Ok(())
    }

    pub fn get_pin_record_raw(&self) -> Option<String> {
        self.get_kv(KV_PIN_LOCK)
    }

    pub fn set_pin_record_raw(&self, val: &str) -> Result<(), String> {
        self.set_kv(KV_PIN_LOCK, val)
    }

    pub fn clear_pin_record(&self) -> Result<(), String> {
        self.remove_kv(KV_PIN_LOCK)
    }

    pub fn get_queue_last_id(&self, queue_key: &str) -> Option<String> {
        self.get_kv(&format!("ws_last_{queue_key}"))
            .filter(|s| !s.is_empty())
    }

    pub fn set_queue_last_id(&self, queue_key: &str, last_id: &str) -> Result<(), String> {
        self.set_kv(&format!("ws_last_{queue_key}"), last_id)
    }

    pub fn get_queue_pre_ids(&self, queue_key: &str) -> Vec<String> {
        self.get_kv(&format!("ws_pre_{queue_key}"))
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn record_queue_cursor(&self, queue_key: &str, last_id: &str) -> Result<(), String> {
        let trimmed = last_id.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        self.set_queue_last_id(queue_key, trimmed)?;
        if trimmed != "0" && trimmed != "1" {
            let mut pre = self.get_queue_pre_ids(queue_key);
            pre.retain(|x| x != trimmed);
            pre.insert(0, trimmed.to_string());
            pre.truncate(10);
            if let Ok(json_str) = serde_json::to_string(&pre) {
                let _ = self.set_kv(&format!("ws_pre_{queue_key}"), &json_str);
            }
        }
        Ok(())
    }

    pub fn reset_all_queue_cursors(&self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM kv WHERE k LIKE 'ws_last_%' OR k LIKE 'ws_pre_%'", [])
            .map_err(|e| format!("reset cursors: {e}"))?;
        Ok(())
    }

    pub fn clear_account_data(&mut self) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| format!("tx clear_acct: {e}"))?;
        tx.execute_batch(
            "DELETE FROM messages;
             DELETE FROM conversations;
             DELETE FROM user_profiles;
             DELETE FROM pinned_messages;
             DELETE FROM kv WHERE k IN ('zpw_sek', 'uid', 'display_name', 'self_avatar_url', 'send2me_id', 'pin_lock_dpapi_v1') OR k LIKE 'ws_last_%' OR k LIKE 'ws_pre_%' OR k LIKE 'pin_board_ver_%';",
        )
        .map_err(|e| format!("clear_account_data: {e}"))?;
        tx.commit().map_err(|e| format!("commit clear_acct: {e}"))?;
        self.conn
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .map_err(|e| format!("vacuum clear_acct: {e}"))?;
        Ok(())
    }

    pub fn upsert_user_profiles(&mut self, profiles: &[(String, String, String)]) -> Result<(), String> {
        if profiles.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|e| format!("tx prof: {e}"))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO user_profiles(uid, name, avatar_url)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(uid) DO UPDATE SET
                        name = CASE
                            WHEN excluded.name != '' AND excluded.name != excluded.uid THEN excluded.name
                            ELSE user_profiles.name
                        END,
                        avatar_url = CASE
                            WHEN excluded.avatar_url != '' THEN excluded.avatar_url
                            ELSE user_profiles.avatar_url
                        END",
                )
                .map_err(|e| format!("prep prof: {e}"))?;
            for (uid, name, avt) in profiles {
                let u = uid.trim();
                if u.is_empty() || (name.trim().is_empty() && avt.trim().is_empty()) {
                    continue;
                }
                stmt.execute(params![u, name.trim(), avt.trim()])
                    .map_err(|e| format!("exec prof: {e}"))?;
            }
        }
        tx.commit().map_err(|e| format!("commit prof: {e}"))
    }

    pub fn get_user_name(&self, uid: &str) -> Option<String> {
        let u = uid.trim();
        if u.is_empty() {
            return None;
        }
        if let Ok(name) = self.conn.query_row::<String, _, _>(
            "SELECT name FROM user_profiles WHERE uid = ?1 AND name != '' AND name != uid LIMIT 1",
            params![u],
            |r| r.get(0),
        ) {
            return Some(name);
        }
        self.conn
            .query_row::<String, _, _>(
                "SELECT name FROM conversations WHERE id = ?1 AND name != '' AND name != peer_id LIMIT 1",
                params![u],
                |r| r.get(0),
            )
            .ok()
    }

    pub fn get_user_name_and_avatar(&self, uid: &str) -> (String, String) {
        let u = uid.trim();
        if u.is_empty() {
            return (String::new(), String::new());
        }
        if let Ok((n, avt)) = self.conn.query_row::<(String, String), _, _>(
            "SELECT name, avatar_url FROM user_profiles WHERE uid = ?1 LIMIT 1",
            params![u],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ) {
            let name = if n.trim().is_empty() || n.trim() == u {
                String::new()
            } else {
                n.trim().to_string()
            };
            if !name.is_empty() || !avt.trim().is_empty() {
                return (name, avt.trim().to_string());
            }
        }
        if let Some(conv) = self.get_conversation(u) {
            let name = if conv.name.trim().is_empty() || conv.name.trim() == u {
                String::new()
            } else {
                conv.name.trim().to_string()
            };
            return (name, conv.avatar_url.trim().to_string());
        }
        (String::new(), String::new())
    }

    pub fn backfill_missing_sender_names(&self) -> usize {
        self.conn
            .execute(
                "UPDATE messages
                 SET sender_name = COALESCE(
                     (SELECT up.name FROM user_profiles up WHERE up.uid = messages.sender_id AND up.name != '' AND up.name != up.uid LIMIT 1),
                     (SELECT c.name FROM conversations c WHERE c.id = messages.sender_id AND c.name != '' AND c.name != c.peer_id LIMIT 1),
                     ''
                 )
                 WHERE is_self = 0 AND sender_name = '' AND sender_id != ''
                   AND (
                       EXISTS (SELECT 1 FROM user_profiles up WHERE up.uid = messages.sender_id AND up.name != '' AND up.name != up.uid)
                       OR EXISTS (SELECT 1 FROM conversations c WHERE c.id = messages.sender_id AND c.name != '' AND c.name != c.peer_id)
                   )",
                [],
            )
            .unwrap_or(0)
    }

    pub fn upsert_conversations(&mut self, convs: &[Conversation]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| format!("tx: {e}"))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(id) DO UPDATE SET
                        name = CASE
                            WHEN excluded.name = '' THEN conversations.name
                            WHEN (conversations.name = '' OR conversations.name = conversations.id OR conversations.name = conversations.peer_id OR conversations.name NOT GLOB '*[^0-9]*')
                            THEN excluded.name
                            WHEN excluded.name != excluded.id AND excluded.name != excluded.peer_id AND excluded.name GLOB '*[^0-9]*'
                            THEN excluded.name
                            ELSE conversations.name
                        END,
                        is_pinned = MAX(conversations.is_pinned, excluded.is_pinned),
                        avatar_url = CASE WHEN excluded.avatar_url != '' THEN excluded.avatar_url ELSE conversations.avatar_url END,
                        last_message = CASE
                            WHEN excluded.last_ts >= conversations.last_ts AND excluded.last_message != '' THEN excluded.last_message
                            WHEN conversations.last_message = '' AND excluded.last_message != '' THEN excluded.last_message
                            ELSE conversations.last_message
                        END,
                        last_ts = MAX(conversations.last_ts, excluded.last_ts)",
                )
                .map_err(|e| format!("prepare conv: {e}"))?;
            for c in convs {
                stmt.execute(params![
                    c.id,
                    c.peer_id,
                    c.name,
                    if c.is_group { 1 } else { 0 },
                    if c.is_pinned { 1 } else { 0 },
                    c.last_message,
                    c.last_ts,
                    c.unread_count,
                    c.avatar_url
                ])
                .map_err(|e| format!("exec conv: {e}"))?;
            }
        }
        tx.commit().map_err(|e| format!("commit conv: {e}"))
    }

    pub fn set_pinned_conversations(&mut self, pinned_ids: &[String]) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(|e| format!("tx pin: {e}"))?;
        tx.execute("UPDATE conversations SET is_pinned = 0", [])
            .map_err(|e| format!("clear pin: {e}"))?;
        {
            let mut stmt = tx
                .prepare("UPDATE conversations SET is_pinned = 1 WHERE id = ?1")
                .map_err(|e| format!("prep pin: {e}"))?;
            for id in pinned_ids {
                let is_grp = id.trim().starts_with('g');
                let canon = canonical_conv_id(id, is_grp);
                let _ = stmt.execute(params![id]);
                if !canon.is_empty() && canon != *id {
                    let _ = stmt.execute(params![canon]);
                }
            }
        }
        tx.commit().map_err(|e| format!("commit pin: {e}"))
    }

    pub fn ensure_conversation_stub(&self, conv_id: &str, peer_id: &str, is_group: bool) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url)
             VALUES (?1, ?2, ?2, ?3, 0, '', 0, 0, '')",
            params![conv_id, peer_id, if is_group { 1 } else { 0 }],
        );
    }

    pub fn reconcile_conversation_timestamps(&self) {
        let _ = self.conn.execute_batch(
            "
            UPDATE conversations
            SET last_ts = (
                    SELECT MAX(m.timestamp_ms) FROM messages m WHERE m.conv_id = conversations.id
                ),
                last_message = COALESCE(
                    (SELECT m.content FROM messages m
                     WHERE m.conv_id = conversations.id
                     ORDER BY m.timestamp_ms DESC,
                              CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                              m.msg_id DESC
                     LIMIT 1),
                    conversations.last_message
                )
            WHERE EXISTS (SELECT 1 FROM messages m WHERE m.conv_id = conversations.id)
              AND (
                  last_ts != (SELECT MAX(m.timestamp_ms) FROM messages m WHERE m.conv_id = conversations.id)
                  OR last_message != COALESCE(
                      (SELECT m.content FROM messages m
                       WHERE m.conv_id = conversations.id
                       ORDER BY m.timestamp_ms DESC,
                                CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                                m.msg_id DESC
                       LIMIT 1),
                      conversations.last_message
                  )
              );
            ",
        );
    }

    fn reconcile_single_conv_impl(&self, conv_id: &str, clear_if_empty: bool) {
        let cid = conv_id.trim();
        if cid.is_empty() {
            return;
        }
        let (primary, alt) = conv_id_variants(cid);
        let where_id = if alt.is_some() {
            "id IN (?1, ?2)"
        } else {
            "id = ?1"
        };
        let sql = if clear_if_empty {
            format!(
                "UPDATE conversations
                 SET last_ts = COALESCE(
                         (SELECT MAX(m.timestamp_ms) FROM messages m WHERE m.conv_id = conversations.id),
                         0
                     ),
                     last_message = COALESCE(
                         (SELECT m.content FROM messages m
                          WHERE m.conv_id = conversations.id
                          ORDER BY m.timestamp_ms DESC,
                                   CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                                   m.msg_id DESC
                          LIMIT 1),
                         CASE
                             WHEN conversations.last_message = 'Lưu trữ đám mây cá nhân' THEN conversations.last_message
                             ELSE ''
                         END
                     )
                 WHERE {where_id}"
            )
        } else {
            format!(
                "UPDATE conversations
                 SET last_ts = (
                         SELECT MAX(m.timestamp_ms) FROM messages m WHERE m.conv_id = conversations.id
                     ),
                     last_message = COALESCE(
                         (SELECT m.content FROM messages m
                          WHERE m.conv_id = conversations.id
                          ORDER BY m.timestamp_ms DESC,
                                   CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                                   m.msg_id DESC
                          LIMIT 1),
                         conversations.last_message
                     )
                 WHERE {where_id}
                   AND EXISTS (SELECT 1 FROM messages m WHERE m.conv_id = conversations.id)
                   AND (
                       last_ts != (SELECT MAX(m.timestamp_ms) FROM messages m WHERE m.conv_id = conversations.id)
                       OR last_message != COALESCE(
                           (SELECT m.content FROM messages m
                            WHERE m.conv_id = conversations.id
                            ORDER BY m.timestamp_ms DESC,
                                     CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                                     m.msg_id DESC
                            LIMIT 1),
                           conversations.last_message
                       )
                   )"
            )
        };
        if let Some(alt_id) = alt {
            let _ = self.conn.execute(&sql, params![primary, alt_id]);
        } else {
            let _ = self.conn.execute(&sql, params![primary]);
        }
    }

    pub fn reconcile_conversation_by_id(&self, conv_id: &str) {
        self.reconcile_single_conv_impl(conv_id, false);
    }

    fn reconcile_single_conv_after_delete(&self, conv_id: &str) {
        self.reconcile_single_conv_impl(conv_id, true);
    }

    pub fn prune_ghost_conversations(&self) -> usize {
        self.conn
            .execute(
                "DELETE FROM conversations
                 WHERE last_ts = 0
                   AND last_message = ''
                   AND (name = '' OR name = peer_id OR name = id)
                   AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.conv_id = conversations.id)",
                [],
            )
            .unwrap_or(0)
    }

    pub fn update_last_seen_msg_id(&self, conv_id: &str, last_msg_id: &str) {
        let trimmed = last_msg_id.trim();
        if trimmed.is_empty() || trimmed == "0" {
            return;
        }
        let current: String = self
            .conn
            .query_row(
                "SELECT last_seen_msg_id FROM conversations WHERE id = ?1",
                params![conv_id],
                |r| r.get(0),
            )
            .unwrap_or_default();
        if compare_zalo_msg_id(trimmed, &current) == Ordering::Greater {
            let _ = self.conn.execute(
                "UPDATE conversations SET last_seen_msg_id = ?2 WHERE id = ?1",
                params![conv_id, trimmed],
            );
        }
    }

    pub fn set_manual_unread_marks(&mut self, unread_ids: &[String]) {
        if let Ok(tx) = self.conn.transaction() {
            let _ = tx.execute("UPDATE conversations SET manual_unread = 0", []);
            if let Ok(mut stmt) =
                tx.prepare("UPDATE conversations SET manual_unread = 1 WHERE id = ?1")
            {
                for id in unread_ids {
                    let is_grp = id.trim().starts_with('g');
                    let canon = canonical_conv_id(id, is_grp);
                    let _ = stmt.execute(params![id]);
                    if !canon.is_empty() && canon != *id {
                        let _ = stmt.execute(params![canon]);
                    }
                }
            }
            let _ = tx.commit();
        }
        self.reconcile_unread_counts();
    }

    pub fn reconcile_unread_counts(&mut self) {
        let Ok(tx) = self.conn.transaction() else {
            return;
        };
        let rows: Vec<(String, String, i32, i32)> = {
            let Ok(mut stmt) = tx.prepare(
                "SELECT id, last_seen_msg_id, manual_unread, unread_count FROM conversations",
            ) else {
                return;
            };
            let Ok(mapped) = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            }) else {
                return;
            };
            mapped.filter_map(Result::ok).collect()
        };

        {
            let Ok(mut sel_stmt) = tx.prepare(
                "SELECT msg_id FROM messages WHERE conv_id = ?1 AND is_self = 0",
            ) else {
                return;
            };
            let Ok(mut upd_stmt) = tx.prepare(
                "UPDATE conversations SET unread_count = ?2 WHERE id = ?1 AND unread_count != ?2",
            ) else {
                return;
            };

            for (conv_id, last_seen, manual_unread, cur_unread) in rows {
                if !last_seen.is_empty() && last_seen != "0" {
                    let Ok(mapped) = sel_stmt.query_map(params![&conv_id], |r| r.get::<_, String>(0)) else {
                        continue;
                    };
                    let newer_count = mapped
                        .flatten()
                        .filter(|mid| {
                            !mid.is_empty()
                                && mid.chars().all(|c| c.is_ascii_digit())
                                && compare_zalo_msg_id(mid, &last_seen) == Ordering::Greater
                        })
                        .count() as i32;
                    let final_unread = if manual_unread != 0 {
                        newer_count.max(1)
                    } else {
                        newer_count
                    };
                    if final_unread != cur_unread {
                        let _ = upd_stmt.execute(params![conv_id, final_unread]);
                    }
                } else if manual_unread != 0 && cur_unread < 1 {
                    let _ = upd_stmt.execute(params![conv_id, 1i32]);
                }
            }
        }
        let _ = tx.commit();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_conversation_preview(
        &self,
        conv_id: &str,
        peer_id: &str,
        name: &str,
        is_group: bool,
        last_message: &str,
        last_ts: i64,
        unread_delta: i32,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, MAX(0, ?7), '')
                 ON CONFLICT(id) DO UPDATE SET
                    name = CASE
                        WHEN excluded.name = '' THEN conversations.name
                        WHEN (conversations.name = '' OR conversations.name = conversations.id OR conversations.name = conversations.peer_id OR conversations.name NOT GLOB '*[^0-9]*')
                        THEN excluded.name
                        ELSE conversations.name
                    END,
                    last_message = CASE
                        WHEN excluded.last_ts >= conversations.last_ts AND excluded.last_message != '' THEN excluded.last_message
                        WHEN conversations.last_message = '' AND excluded.last_message != '' THEN excluded.last_message
                        ELSE conversations.last_message
                    END,
                    last_ts = MAX(conversations.last_ts, excluded.last_ts),
                    unread_count = MAX(0, conversations.unread_count + ?7)",
                params![
                    conv_id,
                    peer_id,
                    name,
                    if is_group { 1 } else { 0 },
                    last_message,
                    last_ts,
                    unread_delta
                ],
            )
            .map_err(|e| format!("update_conv_preview: {e}"))?;
        Ok(())
    }

    pub fn update_conversation_profile(
        &self,
        conv_id: &str,
        peer_id: &str,
        is_group: bool,
        name: &str,
        avatar_url: &str,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url)
                 VALUES (?1, ?2, ?3, ?4, 0, '', 0, 0, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    name = CASE
                        WHEN excluded.name = '' THEN conversations.name
                        WHEN (conversations.name = '' OR conversations.name = conversations.id OR conversations.name = conversations.peer_id OR conversations.name NOT GLOB '*[^0-9]*')
                        THEN excluded.name
                        WHEN excluded.name != excluded.id AND excluded.name != excluded.peer_id AND excluded.name GLOB '*[^0-9]*'
                        THEN excluded.name
                        ELSE conversations.name
                    END,
                    avatar_url = CASE WHEN excluded.avatar_url != '' THEN excluded.avatar_url ELSE conversations.avatar_url END",
                params![
                    conv_id,
                    peer_id,
                    name,
                    if is_group { 1 } else { 0 },
                    avatar_url
                ],
            )
            .map_err(|e| format!("update_conv_profile: {e}"))?;
        Ok(())
    }

    pub fn get_conversation(&self, conv_id: &str) -> Option<Conversation> {
        self.conn
            .query_row(
                "SELECT id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url
                 FROM conversations WHERE id = ?1",
                params![conv_id],
                |r| {
                    Ok(Conversation {
                        id: r.get(0)?,
                        peer_id: r.get(1)?,
                        name: r.get(2)?,
                        is_group: r.get::<_, i32>(3)? != 0,
                        is_pinned: r.get::<_, i32>(4)? != 0,
                        last_message: r.get(5)?,
                        last_ts: r.get(6)?,
                        unread_count: r.get(7)?,
                        avatar_url: r.get(8)?,
                    })
                },
            )
            .ok()
    }

    pub fn clear_unread(&self, conv_id: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE conversations SET unread_count = 0, manual_unread = 0 WHERE id = ?1",
                params![conv_id],
            )
            .map_err(|e| format!("clear_unread: {e}"))?;
        if let Ok(latest) = self.conn.query_row::<String, _, _>(
             "SELECT msg_id FROM messages
              WHERE conv_id = ?1 AND msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' AND msg_id != '0'
              ORDER BY timestamp_ms DESC, CAST(msg_id AS INTEGER) DESC
              LIMIT 1",
            params![conv_id],
            |r| r.get(0),
        ) {
            self.update_last_seen_msg_id(conv_id, &latest);
        }
        Ok(())
    }

    pub fn load_conversations(&self) -> Result<Vec<Conversation>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url
                 FROM conversations
                 ORDER BY is_pinned DESC, last_ts DESC, name COLLATE NOCASE ASC",
            )
            .map_err(|e| format!("prep load_conv: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Conversation {
                    id: r.get(0)?,
                    peer_id: r.get(1)?,
                    name: r.get(2)?,
                    is_group: r.get::<_, i32>(3)? != 0,
                    is_pinned: r.get::<_, i32>(4)? != 0,
                    last_message: r.get(5)?,
                    last_ts: r.get(6)?,
                    unread_count: r.get(7)?,
                    avatar_url: r.get(8)?,
                })
            })
            .map_err(|e| format!("query conv: {e}"))?;
        let mut out = Vec::new();
        for c in rows.flatten() {
            out.push(c);
        }
        Ok(out)
    }
}

const INSERT_MESSAGE_SQL: &str = "
INSERT INTO messages(msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
ON CONFLICT(conv_id, msg_id) DO UPDATE SET
    cli_msg_id = CASE WHEN excluded.cli_msg_id != '' THEN excluded.cli_msg_id ELSE messages.cli_msg_id END,
    sender_id = CASE WHEN messages.sender_id = '' AND excluded.sender_id != '' THEN excluded.sender_id ELSE messages.sender_id END,
    sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE messages.sender_name END,
    thumb_url = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN INSTR(messages.thumb_url, '#frames=') > 0 AND INSTR(excluded.thumb_url, '#frames=') = 0 THEN messages.thumb_url
        WHEN messages.thumb_url != ''
             AND NOT (LOWER(messages.thumb_url) LIKE '%.jxl' OR LOWER(messages.thumb_url) LIKE '%.jxl?%' OR LOWER(messages.thumb_url) LIKE '%.jxl#%' OR INSTR(LOWER(messages.thumb_url), '/jxl/') > 0)
             AND (LOWER(excluded.thumb_url) LIKE '%.jxl' OR LOWER(excluded.thumb_url) LIKE '%.jxl?%' OR LOWER(excluded.thumb_url) LIKE '%.jxl#%' OR INSTR(LOWER(excluded.thumb_url), '/jxl/') > 0)
        THEN messages.thumb_url
        WHEN excluded.thumb_url != '' THEN excluded.thumb_url
        ELSE messages.thumb_url
    END,
    file_url = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.file_url != ''
             AND messages.file_url != messages.thumb_url
             AND excluded.file_url = excluded.thumb_url
        THEN messages.file_url
        WHEN messages.file_url != ''
             AND NOT (LOWER(messages.file_url) LIKE '%.jxl' OR LOWER(messages.file_url) LIKE '%.jxl?%' OR LOWER(messages.file_url) LIKE '%.jxl#%' OR INSTR(LOWER(messages.file_url), '/jxl/') > 0)
             AND (LOWER(excluded.file_url) LIKE '%.jxl' OR LOWER(excluded.file_url) LIKE '%.jxl?%' OR LOWER(excluded.file_url) LIKE '%.jxl#%' OR INSTR(LOWER(excluded.file_url), '/jxl/') > 0)
        THEN messages.file_url
        WHEN excluded.file_url != '' THEN excluded.file_url
        ELSE messages.file_url
    END,
    quote_preview = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN excluded.quote_preview != '' THEN excluded.quote_preview
        ELSE messages.quote_preview
    END,
    reactions = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
        WHEN messages.reactions = '' AND excluded.reactions != '' THEN excluded.reactions
        ELSE messages.reactions
    END,
    timestamp_ms = CASE
        WHEN messages.timestamp_ms <= 0 AND excluded.timestamp_ms > 0 THEN excluded.timestamp_ms
        ELSE messages.timestamp_ms
    END,
    content = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.content
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.content
        WHEN messages.content = '' THEN excluded.content
        WHEN LTRIM(messages.content) LIKE '{%' AND excluded.content != '' AND LTRIM(excluded.content) NOT LIKE '{%' THEN excluded.content
        WHEN LTRIM(excluded.content) LIKE '{%' AND LTRIM(messages.content) NOT LIKE '{%' THEN messages.content
        WHEN LENGTH(excluded.content) > LENGTH(messages.content) THEN excluded.content
        ELSE messages.content
    END,
    msg_type = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.msg_type
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.msg_type
        WHEN (messages.msg_type = '' OR messages.msg_type = 'webchat') AND excluded.msg_type != '' AND excluded.msg_type != 'webchat' THEN excluded.msg_type
        ELSE messages.msg_type
    END";

fn is_real_server_msg_id(msg_id: &str) -> bool {
    let t = msg_id.trim();
    !t.is_empty() && t != "0" && t.chars().all(|c| c.is_ascii_digit())
}

fn is_jxl_url_str(u: &str) -> bool {
    let path = u
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.ends_with(".jxl") || path.contains("/jxl/") || path.ends_with("/jxl")
}

fn is_undo_or_delete_msg_type(mt: &str) -> bool {
    matches!(mt, "chat.undo" | "chat.delete" | "chat.delete.everyone")
}

fn merge_shadow_row_into_msg(target: &mut ChatMessage, shadow: &ChatMessage) {
    if target.sender_id.is_empty() && !shadow.sender_id.is_empty() {
        target.sender_id = shadow.sender_id.clone();
    }
    if target.sender_name.is_empty() && !shadow.sender_name.is_empty() {
        target.sender_name = shadow.sender_name.clone();
    }
    if shadow.timestamp_ms > 0 {
        target.timestamp_ms = shadow.timestamp_ms;
    }
    if is_undo_or_delete_msg_type(&target.msg_type) || is_undo_or_delete_msg_type(&shadow.msg_type) {
        return;
    }
    if target.reactions.is_empty() && !shadow.reactions.is_empty() {
        target.reactions = shadow.reactions.clone();
    }
    if (shadow.thumb_url.contains("#frames=") && !target.thumb_url.contains("#frames="))
        || (target.thumb_url.is_empty() && !shadow.thumb_url.is_empty())
        || (!shadow.thumb_url.is_empty()
            && !is_jxl_url_str(&shadow.thumb_url)
            && is_jxl_url_str(&target.thumb_url))
    {
        target.thumb_url = shadow.thumb_url.clone();
    }

    if !shadow.file_url.is_empty()
        && (target.file_url.is_empty()
            || (shadow.file_url != shadow.thumb_url && target.file_url == target.thumb_url)
            || (!is_jxl_url_str(&shadow.file_url) && is_jxl_url_str(&target.file_url)))
    {
        target.file_url = shadow.file_url.clone();
    }

    if target.quote_preview.is_empty() && !shadow.quote_preview.is_empty() {
        target.quote_preview = shadow.quote_preview.clone();
    }

    let target_json = target.content.trim_start().starts_with('{');
    let shadow_json = shadow.content.trim_start().starts_with('{');
    if target.content.is_empty()
        || (target_json && !shadow.content.is_empty() && !shadow_json)
        || (!shadow_json && shadow.content.len() > target.content.len())
    {
        target.content = shadow.content.clone();
    }

    if (target.msg_type.is_empty() || target.msg_type == "webchat")
        && !shadow.msg_type.is_empty()
        && shadow.msg_type != "webchat"
    {
        target.msg_type = shadow.msg_type.clone();
    }
}

impl Storage {
    pub fn insert_message(&self, m: &ChatMessage) -> Result<(), String> {
        let conv_trim = m.conv_id.trim();
        let msg_trim = m.msg_id.trim();
        if conv_trim.is_empty() || msg_trim.is_empty() {
            return Ok(());
        }
        let cli_trim = m.cli_msg_id.trim();
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| format!("tx insert_msg: {e}"))?;
        if !cli_trim.is_empty() && msg_trim == cli_trim {
            let has_real_server: bool = tx
                .query_row(
                    "SELECT 1 FROM messages
                     WHERE conv_id = ?1 AND cli_msg_id = ?2 AND msg_id != ?2
                       AND msg_id NOT LIKE 'local-%' AND msg_id != '' AND msg_id NOT GLOB '*[^0-9]*'
                     LIMIT 1",
                    params![m.conv_id, cli_trim],
                    |_| Ok(true),
                )
                .unwrap_or(false);
            if has_real_server {
                return Ok(());
            }
        }
        let mut merged = m.clone();
        if !m.msg_id.starts_with("local-") && !cli_trim.is_empty() {
            {
                let mut q_local = tx
                    .prepare(
                        "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                         FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2",
                    )
                    .map_err(|e| format!("prep find_local_msg: {e}"))?;
                let local_rows = q_local
                    .query_map(params![m.conv_id, cli_trim], read_chat_message_row)
                    .map_err(|e| format!("query find_local_msg: {e}"))?;
                for shadow in local_rows.flatten() {
                    merge_shadow_row_into_msg(&mut merged, &shadow);
                }
            }
            tx.execute(
                "DELETE FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2",
                params![m.conv_id, cli_trim],
            )
            .map_err(|e| format!("del_local_msg: {e}"))?;

            if is_real_server_msg_id(msg_trim) && msg_trim != cli_trim {
                let shadow_opt = tx
                    .query_row(
                        "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                         FROM messages WHERE conv_id = ?1 AND msg_id = ?2 AND cli_msg_id = ?2 LIMIT 1",
                        params![m.conv_id, cli_trim],
                        read_chat_message_row,
                    )
                    .ok();
                if let Some(shadow) = shadow_opt {
                    merge_shadow_row_into_msg(&mut merged, &shadow);
                    tx.execute(
                        "DELETE FROM messages WHERE conv_id = ?1 AND msg_id = ?2 AND cli_msg_id = ?2",
                        params![m.conv_id, cli_trim],
                    )
                    .map_err(|e| format!("del_shadow_msg: {e}"))?;
                }
            }
        }
        tx.execute(
            INSERT_MESSAGE_SQL,
            params![
                merged.msg_id,
                merged.cli_msg_id,
                merged.conv_id,
                merged.sender_id,
                merged.sender_name,
                merged.content,
                merged.thumb_url,
                merged.file_url,
                merged.quote_preview,
                merged.reactions,
                merged.timestamp_ms,
                if merged.is_self { 1 } else { 0 },
                merged.msg_type
            ],
        )
        .map_err(|e| format!("insert_msg: {e}"))?;
        tx.commit().map_err(|e| format!("commit insert_msg: {e}"))?;
        Ok(())
    }

    pub fn insert_messages_batch(&mut self, msgs: &[ChatMessage]) -> Result<usize, String> {
        if msgs.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(|e| format!("tx batch_msg: {e}"))?;
        let mut pending_locals: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        {
            let mut q = tx
                .prepare("SELECT conv_id, cli_msg_id FROM messages WHERE msg_id LIKE 'local-%' AND cli_msg_id != ''")
                .map_err(|e| format!("prep find_local_msg: {e}"))?;
            if let Ok(rows) = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for pair in rows.flatten() {
                    pending_locals.insert(pair);
                }
            };
        }
        let mut count = 0usize;
        {
            let mut sel_local_stmt = tx
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2",
                )
                .map_err(|e| format!("prep sel_local_msg: {e}"))?;
            let mut del_local_stmt = tx
                .prepare("DELETE FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2")
                .map_err(|e| format!("prep del_local_msg: {e}"))?;
            let mut sel_shadow_stmt = tx
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages WHERE conv_id = ?1 AND msg_id = ?2 AND cli_msg_id = ?2 LIMIT 1",
                )
                .map_err(|e| format!("prep sel_shadow_msg: {e}"))?;
            let mut del_shadow_stmt = tx
                .prepare("DELETE FROM messages WHERE conv_id = ?1 AND msg_id = ?2 AND cli_msg_id = ?2")
                .map_err(|e| format!("prep del_shadow_msg: {e}"))?;
            let mut has_server_stmt = tx
                .prepare(
                    "SELECT 1 FROM messages
                     WHERE conv_id = ?1 AND cli_msg_id = ?2 AND msg_id != ?2
                       AND msg_id NOT LIKE 'local-%' AND msg_id != '' AND msg_id NOT GLOB '*[^0-9]*'
                     LIMIT 1",
                )
                .map_err(|e| format!("prep has_server_msg: {e}"))?;
            let mut stmt = tx
                .prepare(INSERT_MESSAGE_SQL)
                .map_err(|e| format!("prep batch_msg: {e}"))?;
            for m in msgs {
                let conv_trim = m.conv_id.trim();
                let msg_trim = m.msg_id.trim();
                if conv_trim.is_empty() || msg_trim.is_empty() {
                    continue;
                }
                let cli_trim = m.cli_msg_id.trim();
                if !cli_trim.is_empty() && msg_trim == cli_trim {
                    let exists = has_server_stmt
                        .query_row(params![m.conv_id, cli_trim], |_| Ok(true))
                        .unwrap_or(false);
                    if exists {
                        continue;
                    }
                }
                let mut merged = m.clone();
                if m.msg_id.starts_with("local-") && !cli_trim.is_empty() {
                    pending_locals.insert((m.conv_id.clone(), cli_trim.to_string()));
                } else if !m.msg_id.starts_with("local-") && !cli_trim.is_empty() {
                    if !pending_locals.is_empty()
                        && pending_locals.remove(&(m.conv_id.clone(), cli_trim.to_string()))
                    {
                        if let Ok(rows) = sel_local_stmt.query_map(params![m.conv_id, cli_trim], read_chat_message_row) {
                            for shadow in rows.flatten() {
                                merge_shadow_row_into_msg(&mut merged, &shadow);
                            }
                        }
                        del_local_stmt
                            .execute(params![m.conv_id, cli_trim])
                            .map_err(|e| format!("del_local_msg: {e}"))?;
                    }
                    if is_real_server_msg_id(msg_trim) && msg_trim != cli_trim {
                        if let Ok(shadow) = sel_shadow_stmt.query_row(params![m.conv_id, cli_trim], read_chat_message_row) {
                            merge_shadow_row_into_msg(&mut merged, &shadow);
                            del_shadow_stmt
                                .execute(params![m.conv_id, cli_trim])
                                .map_err(|e| format!("del_shadow_msg: {e}"))?;
                        }
                    }
                }
                stmt.execute(params![
                    merged.msg_id,
                    merged.cli_msg_id,
                    merged.conv_id,
                    merged.sender_id,
                    merged.sender_name,
                    merged.content,
                    merged.thumb_url,
                    merged.file_url,
                    merged.quote_preview,
                    merged.reactions,
                    merged.timestamp_ms,
                    if merged.is_self { 1 } else { 0 },
                    merged.msg_type
                ])
                .map_err(|e| format!("exec batch_msg: {e}"))?;
                count += 1;
            }
        }
        tx.commit().map_err(|e| format!("commit batch_msg: {e}"))?;
        Ok(count)
    }

    pub fn get_message(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        if let Ok(msg) = self.conn.query_row(
            "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
             FROM messages WHERE conv_id = ?1 AND msg_id = ?2 LIMIT 1",
            params![cid, mid],
            read_chat_message_row,
        ) {
            return Some(msg);
        }
        self.conn
            .query_row(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages WHERE conv_id = ?1 AND cli_msg_id = ?2 LIMIT 1",
                params![cid, mid],
                read_chat_message_row,
            )
            .ok()
    }

    pub fn mark_message_undone(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let mut updated = self
            .conn
            .execute(
                "UPDATE messages SET content = '[Tin nhắn đã thu hồi]', thumb_url = '', file_url = '', quote_preview = '', reactions = '', msg_type = 'chat.undo'
                 WHERE conv_id = ?1 AND msg_id = ?2",
                params![cid, mid],
            )
            .ok()?;
        if updated == 0 {
            updated = self
                .conn
                .execute(
                    "UPDATE messages SET content = '[Tin nhắn đã thu hồi]', thumb_url = '', file_url = '', quote_preview = '', reactions = '', msg_type = 'chat.undo'
                     WHERE conv_id = ?1 AND cli_msg_id = ?2",
                    params![cid, mid],
                )
                .ok()?;
        }
        if updated == 0 {
            return None;
        }
        self.get_message(cid, mid)
    }

    pub fn mark_message_deleted(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let mut updated = self
            .conn
            .execute(
                "UPDATE messages SET content = '[Tin nhắn đã xóa]', thumb_url = '', file_url = '', quote_preview = '', reactions = '', msg_type = 'chat.delete'
                 WHERE conv_id = ?1 AND msg_id = ?2",
                params![cid, mid],
            )
            .ok()?;
        if updated == 0 {
            updated = self
                .conn
                .execute(
                    "UPDATE messages SET content = '[Tin nhắn đã xóa]', thumb_url = '', file_url = '', quote_preview = '', reactions = '', msg_type = 'chat.delete'
                     WHERE conv_id = ?1 AND cli_msg_id = ?2",
                    params![cid, mid],
                )
                .ok()?;
        }
        if updated == 0 {
            return None;
        }
        self.get_message(cid, mid)
    }

    pub fn get_latest_msg_ids_by_conv(&self) -> HashMap<String, String> {
        let mut out: HashMap<String, String> = HashMap::new();
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT conv_id, msg_id FROM messages WHERE msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' AND msg_id != '0'",
        ) else {
            return out;
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) else {
            return out;
        };
        for (cid, mid) in rows.flatten() {
            out.entry(cid)
                .and_modify(|cur| {
                    if compare_zalo_msg_id(&mid, cur) == Ordering::Greater {
                        *cur = mid.clone();
                    }
                })
                .or_insert(mid);
        }
        out
    }

    pub fn get_oldest_msg_id(&self, conv_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT msg_id FROM messages
                 WHERE conv_id = ?1 AND msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' AND msg_id != '0'
                 ORDER BY timestamp_ms ASC, CAST(msg_id AS INTEGER) ASC
                 LIMIT 1",
                params![conv_id],
                |r| r.get(0),
            )
            .ok()
    }

    pub fn count_messages_for_conv(&self, conv_id: &str) -> usize {
        let (primary, alt) = conv_id_variants(conv_id);
        let res = if let Some(alt_id) = alt {
            self.conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = ?1 OR conv_id = ?2",
                params![primary, alt_id],
                |r| r.get::<_, i64>(0),
            )
        } else {
            self.conn.query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = ?1",
                params![primary],
                |r| r.get::<_, i64>(0),
            )
        };
        res.unwrap_or(0).max(0) as usize
    }

    pub fn total_message_count(&self) -> usize {
        self.conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    pub fn append_message_reaction(&self, conv_id: &str, msg_id: &str, emoji: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        let emoji = emoji.trim();
        if cid.is_empty() || mid.is_empty() || emoji.is_empty() {
            return None;
        }
        let mut msg = self.get_message(cid, mid)?;
        if !msg.reactions.split_whitespace().any(|t| t == emoji) {
            if msg.reactions.is_empty() {
                msg.reactions = emoji.to_string();
            } else {
                msg.reactions = format!("{} {}", msg.reactions, emoji);
            }
            let updated = self
                .conn
                .execute(
                    "UPDATE messages SET reactions = ?3 WHERE conv_id = ?1 AND msg_id = ?2",
                    params![cid, msg.msg_id, msg.reactions],
                )
                .ok()?;
            if updated == 0 {
                return None;
            }
        }
        Some(msg)
    }

    pub fn clear_message_reactions(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let msg = self.get_message(cid, mid)?;
        let updated = self
            .conn
            .execute(
                "UPDATE messages SET reactions = '' WHERE conv_id = ?1 AND msg_id = ?2",
                params![cid, msg.msg_id],
            )
            .ok()?;
        if updated == 0 {
            return None;
        }
        self.get_message(cid, &msg.msg_id)
    }

    pub fn update_message_thumb(&self, conv_id: &str, msg_id: &str, thumb_url: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let mut updated = self
            .conn
            .execute(
                "UPDATE messages SET thumb_url = ?3 WHERE conv_id = ?1 AND msg_id = ?2",
                params![cid, mid, thumb_url],
            )
            .ok()?;
        if updated == 0 {
            updated = self
                .conn
                .execute(
                    "UPDATE messages SET thumb_url = ?3 WHERE conv_id = ?1 AND cli_msg_id = ?2",
                    params![cid, mid, thumb_url],
                )
                .ok()?;
        }
        if updated == 0 {
            return None;
        }
        self.get_message(cid, mid)
    }

    pub fn load_messages(&self, conv_id: &str, limit: usize) -> Result<Vec<ChatMessage>, String> {
        let (primary, alt) = conv_id_variants(conv_id);
        let mut out = Vec::new();
        if let Some(alt_id) = alt {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id IN (?1, ?2)
                     ORDER BY timestamp_ms DESC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                              msg_id DESC
                     LIMIT ?3",
                )
                .map_err(|e| format!("prep load_msg: {e}"))?;
            let rows = stmt
                .query_map(params![primary, alt_id, limit as i64], read_chat_message_row)
                .map_err(|e| format!("query msg: {e}"))?;
            for m in rows.flatten() {
                out.push(m);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id = ?1
                     ORDER BY timestamp_ms DESC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                              msg_id DESC
                     LIMIT ?2",
                )
                .map_err(|e| format!("prep load_msg: {e}"))?;
            let rows = stmt
                .query_map(params![primary, limit as i64], read_chat_message_row)
                .map_err(|e| format!("query msg: {e}"))?;
            for m in rows.flatten() {
                out.push(m);
            }
        }
        out.reverse();
        Ok(out)
    }

    pub fn upsert_ai_message(&self, msg: &AiMessageRecord) -> Result<(), String> {
        let citations_json = serde_json::to_string(&msg.citations).unwrap_or_else(|_| "[]".into());
        self.conn
            .execute(
                "INSERT INTO ai_messages(
                     id, role, mode, content, attachment_name, attachment_path,
                     image_path, file_path, file_name, file_size, citations_json, timestamp_ms, is_error
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(id) DO UPDATE SET
                     content = excluded.content,
                     image_path = excluded.image_path,
                     file_path = excluded.file_path,
                     file_name = excluded.file_name,
                     file_size = excluded.file_size,
                     citations_json = excluded.citations_json,
                     is_error = excluded.is_error",
                params![
                    msg.id,
                    msg.role,
                    msg.mode,
                    msg.content,
                    msg.attachment_name,
                    msg.attachment_path,
                    msg.image_path,
                    msg.file_path,
                    msg.file_name,
                    msg.file_size as i64,
                    citations_json,
                    msg.timestamp_ms,
                    if msg.is_error { 1 } else { 0 },
                ],
            )
            .map_err(|e| format!("upsert_ai_message: {e}"))?;
        Ok(())
    }

    pub fn load_ai_messages(&self, limit: usize) -> Result<Vec<AiMessageRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, role, mode, content, attachment_name, attachment_path,
                        image_path, file_path, file_name, file_size, citations_json, timestamp_ms, is_error
                 FROM ai_messages
                 ORDER BY timestamp_ms DESC
                 LIMIT ?1",
            )
            .map_err(|e| format!("prep load_ai_messages: {e}"))?;
        let mut out = Vec::new();
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                let cit_raw: String = r.get(10)?;
                let citations: Vec<AiCitation> = serde_json::from_str(&cit_raw).unwrap_or_default();
                let sz: i64 = r.get(9)?;
                let err_flag: i64 = r.get(12)?;
                Ok(AiMessageRecord {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    mode: r.get(2)?,
                    content: r.get(3)?,
                    attachment_name: r.get(4)?,
                    attachment_path: r.get(5)?,
                    image_path: r.get(6)?,
                    file_path: r.get(7)?,
                    file_name: r.get(8)?,
                    file_size: sz.max(0) as u64,
                    citations,
                    timestamp_ms: r.get(11)?,
                    is_error: err_flag != 0,
                    streaming: false,
                })
            })
            .map_err(|e| format!("query ai_messages: {e}"))?;
        for row in rows.flatten() {
            out.push(row);
        }
        out.reverse();
        Ok(out)
    }

    pub fn clear_ai_messages(&self) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM ai_messages", [])
            .map_err(|e| format!("clear_ai_messages: {e}"))?;
        Ok(())
    }

    pub fn set_conversation_pinned(&self, conv_id: &str, pinned: bool) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE conversations SET is_pinned = ?2 WHERE id = ?1",
                params![conv_id.trim(), if pinned { 1 } else { 0 }],
            )
            .map_err(|e| format!("set_conversation_pinned: {e}"))?;
        Ok(())
    }

    pub fn replace_pinned_messages(
        &mut self,
        conv_id: &str,
        items: &[PinnedMessage],
        board_version: i64,
    ) -> Result<(), String> {
        let (primary, alt) = conv_id_variants(conv_id);
        let key_primary = if primary.is_empty() {
            conv_id.trim().to_string()
        } else {
            primary
        };
        if key_primary.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(|e| format!("tx pinned: {e}"))?;
        if let Some(ref alt_id) = alt {
            tx.execute(
                "DELETE FROM pinned_messages WHERE conv_id IN (?1, ?2)",
                params![key_primary, alt_id],
            )
            .map_err(|e| format!("del pinned: {e}"))?;
        } else {
            tx.execute(
                "DELETE FROM pinned_messages WHERE conv_id = ?1",
                params![key_primary],
            )
            .map_err(|e| format!("del pinned: {e}"))?;
        }
        {
            let mut stmt = tx
                .prepare(
                    "INSERT OR REPLACE INTO pinned_messages(
                        conv_id, topic_id, topic_type, msg_id, cli_msg_id,
                        sender_id, sender_name, preview, thumb_url, href,
                        create_time_ms, msg_timestamp_ms, board_version, sort_order
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                )
                .map_err(|e| format!("prep ins pinned: {e}"))?;
            for (idx, item) in items.iter().enumerate() {
                if item.topic_id.trim().is_empty() {
                    continue;
                }
                let ver = if item.board_version > 0 {
                    item.board_version
                } else {
                    board_version.max(0)
                };
                stmt.execute(params![
                    key_primary,
                    item.topic_id.trim(),
                    item.topic_type,
                    item.msg_id.trim(),
                    item.cli_msg_id.trim(),
                    item.sender_id.trim(),
                    item.sender_name.trim(),
                    item.preview.trim(),
                    item.thumb_url.trim(),
                    item.href.trim(),
                    item.create_time_ms,
                    item.msg_timestamp_ms,
                    ver,
                    idx as i64,
                ])
                .map_err(|e| format!("exec ins pinned: {e}"))?;
            }
        }
        if board_version > 0 {
            tx.execute(
                "INSERT INTO kv(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![format!("pin_board_ver_{key_primary}"), board_version.to_string()],
            )
            .map_err(|e| format!("kv pin_board_ver: {e}"))?;
        }
        tx.commit().map_err(|e| format!("commit pinned: {e}"))
    }

    pub fn load_pinned_messages(&self, conv_id: &str) -> Result<(Vec<PinnedMessage>, i64), String> {
        let (primary, alt) = conv_id_variants(conv_id);
        let key_primary = if primary.is_empty() {
            conv_id.trim().to_string()
        } else {
            primary
        };
        if key_primary.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let mut out = Vec::new();
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<PinnedMessage> {
            Ok(PinnedMessage {
                conv_id: r.get(0)?,
                topic_id: r.get(1)?,
                topic_type: r.get(2)?,
                msg_id: r.get(3)?,
                cli_msg_id: r.get(4)?,
                sender_id: r.get(5)?,
                sender_name: r.get(6)?,
                preview: r.get(7)?,
                thumb_url: r.get(8)?,
                href: r.get(9)?,
                create_time_ms: r.get(10)?,
                msg_timestamp_ms: r.get(11)?,
                board_version: r.get(12)?,
            })
        };
        if let Some(ref alt_id) = alt {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT conv_id, topic_id, topic_type, msg_id, cli_msg_id,
                            sender_id, sender_name, preview, thumb_url, href,
                            create_time_ms, msg_timestamp_ms, board_version
                     FROM pinned_messages
                     WHERE conv_id IN (?1, ?2)
                     ORDER BY sort_order ASC, create_time_ms DESC",
                )
                .map_err(|e| format!("prep load pinned: {e}"))?;
            for row in stmt
                .query_map(params![key_primary, alt_id], map_row)
                .map_err(|e| format!("query load pinned: {e}"))?
                .flatten()
            {
                out.push(row);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT conv_id, topic_id, topic_type, msg_id, cli_msg_id,
                            sender_id, sender_name, preview, thumb_url, href,
                            create_time_ms, msg_timestamp_ms, board_version
                     FROM pinned_messages
                     WHERE conv_id = ?1
                     ORDER BY sort_order ASC, create_time_ms DESC",
                )
                .map_err(|e| format!("prep load pinned: {e}"))?;
            for row in stmt
                .query_map(params![key_primary], map_row)
                .map_err(|e| format!("query load pinned: {e}"))?
                .flatten()
            {
                out.push(row);
            }
        }
        let kv_ver = self
            .get_kv(&format!("pin_board_ver_{key_primary}"))
            .or_else(|| alt.as_deref().and_then(|a| self.get_kv(&format!("pin_board_ver_{a}"))))
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(0);
        let row_ver = out.iter().map(|p| p.board_version).max().unwrap_or(0);
        Ok((out, kv_ver.max(row_ver)))
    }

    pub fn find_message_by_id_or_cli(
        &self,
        conv_id: &str,
        msg_id: &str,
        cli_msg_id: &str,
    ) -> Option<ChatMessage> {
        let (primary, alt) = conv_id_variants(conv_id);
        let mid = msg_id.trim();
        let cid = cli_msg_id.trim();
        if !mid.is_empty() {
            if let Some(m) = self
                .get_message(&primary, mid)
                .or_else(|| alt.as_deref().and_then(|a| self.get_message(a, mid)))
            {
                return Some(m);
            }
        }
        if !cid.is_empty() && cid != mid {
            if let Some(ref alt_id) = alt {
                if let Ok(m) = self.conn.query_row(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages WHERE conv_id IN (?1, ?2) AND cli_msg_id = ?3 LIMIT 1",
                    params![primary, alt_id, cid],
                    read_chat_message_row,
                ) {
                    return Some(m);
                }
            } else if let Ok(m) = self.conn.query_row(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages WHERE conv_id = ?1 AND cli_msg_id = ?2 LIMIT 1",
                params![primary, cid],
                read_chat_message_row,
            ) {
                return Some(m);
            }
        }
        None
    }

    pub fn set_conversation_manual_unread(&self, conv_id: &str, unread: bool) -> Result<(), String> {
        let flag = if unread { 1 } else { 0 };
        self.conn
            .execute(
                "UPDATE conversations
                 SET manual_unread = ?2,
                     unread_count = CASE
                         WHEN ?2 != 0 AND unread_count = 0 THEN 1
                         WHEN ?2 = 0 THEN 0
                         ELSE unread_count
                     END
                 WHERE id = ?1",
                params![conv_id.trim(), flag],
            )
            .map_err(|e| format!("set_conversation_manual_unread: {e}"))?;
        Ok(())
    }

    pub fn ensure_direct_conversation(
        &self,
        uid: &str,
        name: &str,
        avatar_url: &str,
    ) -> Result<Conversation, String> {
        let u = canonical_conv_id(uid, false);
        if u.is_empty() {
            return Err("UID trống".to_string());
        }
        let fallback_name = if name.trim().is_empty() {
            self.get_user_name(&u).unwrap_or_else(|| u.clone())
        } else {
            name.trim().to_string()
        };
        self.update_conversation_profile(&u, &u, false, &fallback_name, avatar_url.trim())?;
        self.get_conversation(&u)
            .ok_or_else(|| "Không tạo được hội thoại".to_string())
    }

    fn repair_step_merge_and_rescue_tx(&mut self, stats: &mut DbRepairStats) -> Result<(), String> {
        #[derive(Clone)]
        struct RawConvRow {
            id: String,
            peer_id: String,
            name: String,
            is_group: bool,
            is_pinned: i32,
            last_message: String,
            last_ts: i64,
            unread_count: i32,
            avatar_url: String,
            last_seen_msg_id: String,
            manual_unread: i32,
        }

        let tx = self.conn.transaction().map_err(|e| format!("tx merge_rescue: {e}"))?;
        let mut merged_convs = 0usize;
        let mut merged_u_prefix_msgs = 0usize;
        let mut rescued_orphan_convs = 0usize;

        let conv_rows: Vec<RawConvRow> = {
            let mut st = tx
                .prepare(
                    "SELECT id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url, last_seen_msg_id, manual_unread FROM conversations",
                )
                .map_err(|e| format!("prep convs: {e}"))?;
            let mapped = st
                .query_map([], |r| {
                    Ok(RawConvRow {
                        id: r.get(0)?,
                        peer_id: r.get(1)?,
                        name: r.get(2)?,
                        is_group: r.get::<_, i32>(3)? != 0,
                        is_pinned: r.get(4)?,
                        last_message: r.get(5)?,
                        last_ts: r.get(6)?,
                        unread_count: r.get(7)?,
                        avatar_url: r.get(8)?,
                        last_seen_msg_id: r.get(9)?,
                        manual_unread: r.get(10)?,
                    })
                })
                .map_err(|e| format!("query convs: {e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read convs: {e}"))?
        };

        let existing_ids: HashSet<String> = conv_rows.iter().map(|c| c.id.clone()).collect();
        let mut groups: HashMap<(String, bool), Vec<RawConvRow>> = HashMap::new();
        for row in conv_rows {
            let base_peer = if !row.peer_id.trim().is_empty() {
                canonical_conv_id(&row.peer_id, false)
            } else {
                canonical_conv_id(&row.id, false)
            };
            let mut dst_id = canonical_conv_id(&row.id, row.is_group);
            // Also fold short "u<digits>" if its raw "<digits>" sibling already exists as 1-1 conv.
            if !row.is_group && dst_id == row.id {
                if let Some(stripped) = row.id.strip_prefix('u') {
                    if !stripped.is_empty()
                        && stripped.chars().all(|c| c.is_ascii_digit())
                        && existing_ids.contains(stripped)
                    {
                        dst_id = stripped.to_string();
                    }
                }
            }
            let group_key = if !base_peer.is_empty() && row.is_group {
                (format!("g{}", base_peer.trim_start_matches('g')), true)
            } else if !base_peer.is_empty() && !row.is_group && dst_id == base_peer {
                (base_peer, false)
            } else {
                (dst_id, row.is_group)
            };
            groups.entry(group_key).or_default().push(row);
        }

        let is_good_name = |c: &RawConvRow| -> bool {
            let n = c.name.trim();
            !n.is_empty() && n != c.id && n != c.peer_id
        };

        const MERGE_MSG_SQL: &str = "
            INSERT INTO messages(msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type)
            SELECT msg_id, cli_msg_id, ?2, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
            FROM messages WHERE conv_id = ?1
            ON CONFLICT(conv_id, msg_id) DO UPDATE SET
                cli_msg_id = CASE WHEN excluded.cli_msg_id != '' THEN excluded.cli_msg_id ELSE messages.cli_msg_id END,
                sender_id = CASE WHEN messages.sender_id = '' AND excluded.sender_id != '' THEN excluded.sender_id ELSE messages.sender_id END,
                sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE messages.sender_name END,
                thumb_url = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN INSTR(messages.thumb_url, '#frames=') > 0 AND INSTR(excluded.thumb_url, '#frames=') = 0 THEN messages.thumb_url
                    WHEN messages.thumb_url != ''
                         AND NOT (LOWER(messages.thumb_url) LIKE '%.jxl' OR LOWER(messages.thumb_url) LIKE '%.jxl?%' OR LOWER(messages.thumb_url) LIKE '%.jxl#%' OR INSTR(LOWER(messages.thumb_url), '/jxl/') > 0)
                         AND (LOWER(excluded.thumb_url) LIKE '%.jxl' OR LOWER(excluded.thumb_url) LIKE '%.jxl?%' OR LOWER(excluded.thumb_url) LIKE '%.jxl#%' OR INSTR(LOWER(excluded.thumb_url), '/jxl/') > 0)
                    THEN messages.thumb_url
                    WHEN excluded.thumb_url != '' THEN excluded.thumb_url
                    ELSE messages.thumb_url
                END,
                file_url = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.file_url != ''
                         AND messages.file_url != messages.thumb_url
                         AND excluded.file_url = excluded.thumb_url
                    THEN messages.file_url
                    WHEN messages.file_url != ''
                         AND NOT (LOWER(messages.file_url) LIKE '%.jxl' OR LOWER(messages.file_url) LIKE '%.jxl?%' OR LOWER(messages.file_url) LIKE '%.jxl#%' OR INSTR(LOWER(messages.file_url), '/jxl/') > 0)
                         AND (LOWER(excluded.file_url) LIKE '%.jxl' OR LOWER(excluded.file_url) LIKE '%.jxl?%' OR LOWER(excluded.file_url) LIKE '%.jxl#%' OR INSTR(LOWER(excluded.file_url), '/jxl/') > 0)
                    THEN messages.file_url
                    WHEN excluded.file_url != '' THEN excluded.file_url
                    ELSE messages.file_url
                END,
                quote_preview = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN excluded.quote_preview != '' THEN excluded.quote_preview
                    ELSE messages.quote_preview
                END,
                reactions = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN ''
                    WHEN messages.reactions = '' AND excluded.reactions != '' THEN excluded.reactions
                    ELSE messages.reactions
                END,
                content = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.content
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.content
                    WHEN messages.content = '' THEN excluded.content
                    WHEN LTRIM(messages.content) LIKE '{%' AND excluded.content != '' AND LTRIM(excluded.content) NOT LIKE '{%' THEN excluded.content
                    WHEN LTRIM(excluded.content) LIKE '{%' AND LTRIM(messages.content) NOT LIKE '{%' THEN messages.content
                    WHEN LENGTH(excluded.content) > LENGTH(messages.content) THEN excluded.content
                    ELSE messages.content
                END,
                msg_type = CASE
                    WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.msg_type
                    WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.msg_type
                    WHEN (messages.msg_type = '' OR messages.msg_type = 'webchat') AND excluded.msg_type != '' AND excluded.msg_type != 'webchat' THEN excluded.msg_type
                    ELSE messages.msg_type
                END";

        for ((canon_id, is_group), rows) in groups {
            if canon_id.is_empty() {
                continue;
            }
            let needs_work = rows.len() > 1 || rows.iter().any(|r| r.id != canon_id);
            if !needs_work {
                continue;
            }
            let canon_peer = if is_group {
                canon_id.trim_start_matches('g').to_string()
            } else {
                canon_id.clone()
            };
            let mut best_name = String::new();
            let mut best_name_good = false;
            let mut best_avatar = String::new();
            let mut best_pinned = 0i32;
            let mut best_manual_unread = 0i32;
            let mut best_unread = 0i32;
            let mut best_last_seen = String::new();
            let mut best_last_ts = 0i64;
            let mut best_last_msg = String::new();

            for r in &rows {
                let good = is_good_name(r);
                if good && (!best_name_good || r.id == canon_id) {
                    best_name = r.name.clone();
                    best_name_good = true;
                } else if best_name.is_empty() && !r.name.trim().is_empty() {
                    best_name = r.name.clone();
                }
                if !r.avatar_url.trim().is_empty() && (best_avatar.is_empty() || r.id == canon_id) {
                    best_avatar = r.avatar_url.clone();
                }
                best_pinned = best_pinned.max(r.is_pinned);
                best_manual_unread = best_manual_unread.max(r.manual_unread);
                best_unread = best_unread.max(r.unread_count);
                if compare_zalo_msg_id(&r.last_seen_msg_id, &best_last_seen) == Ordering::Greater {
                    best_last_seen = r.last_seen_msg_id.clone();
                }
                if r.last_ts >= best_last_ts && !r.last_message.trim().is_empty() {
                    best_last_ts = r.last_ts;
                    best_last_msg = r.last_message.clone();
                } else if r.last_ts > best_last_ts {
                    best_last_ts = r.last_ts;
                }
            }
            if best_name.is_empty() {
                best_name = canon_peer.clone();
            }

            tx.execute(
                "INSERT INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url, last_seen_msg_id, manual_unread)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                    peer_id = excluded.peer_id,
                    name = excluded.name,
                    is_pinned = excluded.is_pinned,
                    last_message = excluded.last_message,
                    last_ts = excluded.last_ts,
                    unread_count = excluded.unread_count,
                    avatar_url = excluded.avatar_url,
                    last_seen_msg_id = excluded.last_seen_msg_id,
                    manual_unread = excluded.manual_unread",
                params![
                    canon_id,
                    canon_peer,
                    best_name,
                    if is_group { 1 } else { 0 },
                    best_pinned,
                    best_last_msg,
                    best_last_ts,
                    best_unread,
                    best_avatar,
                    best_last_seen,
                    best_manual_unread
                ],
            )
            .map_err(|e| format!("upsert merged conv {canon_id}: {e}"))?;

            for r in &rows {
                if r.id != canon_id {
                    let moved = tx
                        .execute(MERGE_MSG_SQL, params![r.id, canon_id])
                        .map_err(|e| format!("merge msgs {} -> {}: {e}", r.id, canon_id))?;
                    tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![r.id])
                        .map_err(|e| format!("delete old conv msgs {}: {e}", r.id))?;
                    tx.execute("DELETE FROM conversations WHERE id = ?1", params![r.id])
                        .map_err(|e| format!("delete old conv {}: {e}", r.id))?;
                    merged_u_prefix_msgs += moved;
                    merged_convs += 1;
                }
            }
        }

        // Also normalize any message conv_ids with "u<>=6 digits>" and rescue orphan message conv_ids.
        let orphan_cids: Vec<String> = {
            let mut st = tx
                .prepare(
                    "SELECT DISTINCT m.conv_id
                     FROM messages m
                     LEFT JOIN conversations c ON c.id = m.conv_id
                     WHERE c.id IS NULL OR (m.conv_id LIKE 'u%' AND LENGTH(m.conv_id) >= 7 AND SUBSTR(m.conv_id, 2) NOT GLOB '*[^0-9]*')",
                )
                .map_err(|e| format!("prep orphan_cids: {e}"))?;
            let rows = st
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| format!("query orphan_cids: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read orphan_cids: {e}"))?
        };

        for src_cid in orphan_cids {
            let is_grp = src_cid.starts_with('g');
            let canon_cid = canonical_conv_id(&src_cid, is_grp);
            if canon_cid.is_empty() {
                continue;
            }
            let peer_id = if is_grp {
                canon_cid.trim_start_matches('g').to_string()
            } else {
                canon_cid.clone()
            };
            let (prof_name, prof_avt) = if !is_grp {
                tx.query_row::<(String, String), _, _>(
                    "SELECT name, avatar_url FROM user_profiles WHERE uid = ?1 LIMIT 1",
                    params![peer_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap_or_else(|_| (peer_id.clone(), String::new()))
            } else {
                (peer_id.clone(), String::new())
            };
            let conv_name = if prof_name.trim().is_empty() {
                peer_id.clone()
            } else {
                prof_name
            };
            let inserted_conv = tx
                .execute(
                    "INSERT OR IGNORE INTO conversations(id, peer_id, name, is_group, is_pinned, last_message, last_ts, unread_count, avatar_url)
                     VALUES (?1, ?2, ?3, ?4, 0, '', 0, 0, ?5)",
                    params![canon_cid, peer_id, conv_name, if is_grp { 1 } else { 0 }, prof_avt],
                )
                .map_err(|e| format!("rescue orphan conv {canon_cid}: {e}"))?;
            if inserted_conv > 0 {
                rescued_orphan_convs += 1;
            }
            if src_cid != canon_cid {
                let moved = tx
                    .execute(MERGE_MSG_SQL, params![src_cid, canon_cid])
                    .map_err(|e| format!("merge orphan msgs {src_cid} -> {canon_cid}: {e}"))?;
                tx.execute("DELETE FROM messages WHERE conv_id = ?1", params![src_cid])
                    .map_err(|e| format!("delete orphan msgs {src_cid}: {e}"))?;
                merged_u_prefix_msgs += moved;
            }
        }

        tx.commit().map_err(|e| format!("commit merge_rescue: {e}"))?;
        stats.merged_convs += merged_convs;
        stats.merged_u_prefix_msgs += merged_u_prefix_msgs;
        stats.rescued_orphan_convs += rescued_orphan_convs;
        Ok(())
    }

    fn repair_step_dedupe_cli_msg_id_tx(&mut self, stats: &mut DbRepairStats) -> Result<(), String> {
        struct DedupeMsgRow {
            msg_id: String,
            sender_name: String,
            content: String,
            thumb_url: String,
            file_url: String,
            quote_preview: String,
            reactions: String,
            msg_type: String,
        }

        let tx = self.conn.transaction().map_err(|e| format!("tx dedupe: {e}"))?;
        let dup_keys: Vec<(String, String)> = {
            let mut st = tx
                .prepare(
                    "SELECT conv_id, cli_msg_id
                     FROM messages
                     WHERE cli_msg_id != '' AND cli_msg_id != '0'
                     GROUP BY conv_id, cli_msg_id
                     HAVING COUNT(*) > 1",
                )
                .map_err(|e| format!("prep dup_keys: {e}"))?;
            let mapped = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| format!("query dup_keys: {e}"))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read dup_keys: {e}"))?
        };

        let mut deduped = 0usize;
        if !dup_keys.is_empty() {
            let mut sel = tx
                .prepare(
                    "SELECT msg_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, msg_type
                     FROM messages
                     WHERE conv_id = ?1 AND cli_msg_id = ?2",
                )
                .map_err(|e| format!("prep dedupe rows: {e}"))?;
            let mut upd = tx
                .prepare(
                    "UPDATE messages
                     SET sender_name = ?3, content = ?4, thumb_url = ?5, file_url = ?6, quote_preview = ?7, reactions = ?8, msg_type = ?9
                     WHERE conv_id = ?1 AND msg_id = ?2",
                )
                .map_err(|e| format!("prep dedupe upd: {e}"))?;
            let mut del = tx
                .prepare("DELETE FROM messages WHERE conv_id = ?1 AND msg_id = ?2")
                .map_err(|e| format!("prep dedupe del: {e}"))?;

            for (conv_id, cli_msg_id) in dup_keys {
                let rows: Vec<DedupeMsgRow> = sel
                    .query_map(params![&conv_id, &cli_msg_id], |r| {
                        Ok(DedupeMsgRow {
                            msg_id: r.get(0)?,
                            sender_name: r.get(1)?,
                            content: r.get(2)?,
                            thumb_url: r.get(3)?,
                            file_url: r.get(4)?,
                            quote_preview: r.get(5)?,
                            reactions: r.get(6)?,
                            msg_type: r.get(7)?,
                        })
                    })
                    .map_err(|e| format!("query dedupe group: {e}"))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("read dedupe group: {e}"))?;

                let winner_idx = rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| is_real_server_msg_id(&r.msg_id) && r.msg_id != cli_msg_id)
                    .max_by(|(_, a), (_, b)| compare_zalo_msg_id(&a.msg_id, &b.msg_id))
                    .map(|(i, _)| i)
                    .or_else(|| {
                        let has_local = rows.iter().any(|r| r.msg_id.starts_with("local-"));
                        if has_local {
                            rows.iter().position(|r| r.msg_id == cli_msg_id)
                        } else {
                            None
                        }
                    });

                let Some(w_idx) = winner_idx else {
                    continue;
                };

                let mut w_sender = rows[w_idx].sender_name.clone();
                let mut w_content = rows[w_idx].content.clone();
                let mut w_thumb = rows[w_idx].thumb_url.clone();
                let mut w_file = rows[w_idx].file_url.clone();
                let mut w_quote = rows[w_idx].quote_preview.clone();
                let mut w_reactions = rows[w_idx].reactions.clone();
                let mut w_type = rows[w_idx].msg_type.clone();
                let winner_id = rows[w_idx].msg_id.clone();
                let winner_recalled = matches!(
                    w_type.as_str(),
                    "chat.undo" | "chat.delete" | "chat.delete.everyone"
                );
                let mut shadow_ids = Vec::new();
                let mut winner_dirty = false;

                for (i, r) in rows.iter().enumerate() {
                    if i == w_idx {
                        continue;
                    }
                    let is_shadow = r.msg_id == cli_msg_id || r.msg_id.starts_with("local-");
                    if !is_shadow {
                        continue;
                    }
                    if w_sender.is_empty() && !r.sender_name.is_empty() {
                        w_sender = r.sender_name.clone();
                        winner_dirty = true;
                    }
                    if !winner_recalled {
                        if w_thumb.is_empty()
                            && is_valid_thumb_url_for_msg(&w_type, &r.thumb_url, &w_file)
                        {
                            w_thumb = r.thumb_url.clone();
                            winner_dirty = true;
                        }
                        if w_file.is_empty()
                            && !r.file_url.is_empty()
                            && !r.file_url.trim().starts_with("local://")
                        {
                            w_file = r.file_url.clone();
                            winner_dirty = true;
                        }
                        if w_quote.is_empty() && !r.quote_preview.is_empty() {
                            w_quote = r.quote_preview.clone();
                            winner_dirty = true;
                        }
                        if w_reactions.is_empty() && !r.reactions.is_empty() {
                            w_reactions = r.reactions.clone();
                            winner_dirty = true;
                        }
                        if w_content.is_empty() && !r.content.is_empty() {
                            w_content = r.content.clone();
                            winner_dirty = true;
                        }
                        if (w_type.is_empty() || w_type == "webchat")
                            && !r.msg_type.is_empty()
                            && r.msg_type != "webchat"
                            && !matches!(
                                r.msg_type.as_str(),
                                "chat.undo" | "chat.delete" | "chat.delete.everyone"
                            )
                        {
                            w_type = r.msg_type.clone();
                            winner_dirty = true;
                        }
                    }
                    shadow_ids.push(r.msg_id.clone());
                }

                if shadow_ids.is_empty() {
                    continue;
                }
                if winner_dirty {
                    upd.execute(params![
                        &conv_id,
                        &winner_id,
                        &w_sender,
                        &w_content,
                        &w_thumb,
                        &w_file,
                        &w_quote,
                        &w_reactions,
                        &w_type
                    ])
                    .map_err(|e| format!("update dedupe winner {winner_id}: {e}"))?;
                }
                for sid in shadow_ids {
                    let removed = del
                        .execute(params![&conv_id, &sid])
                        .map_err(|e| format!("delete dedupe shadow {sid}: {e}"))?;
                    deduped += removed;
                }
            }
        }

        tx.commit().map_err(|e| format!("commit dedupe: {e}"))?;
        stats.deduped_msgs += deduped;
        Ok(())
    }

    fn repair_step_payloads_and_thumbs_tx(&mut self, stats: &mut DbRepairStats) -> Result<(), String> {
        struct PayloadRow {
            cid: String,
            mid: String,
            content: String,
            thumb_url: String,
            file_url: String,
            msg_type: String,
        }
        struct ThumbAuditRow {
            cid: String,
            mid: String,
            msg_type: String,
            thumb_url: String,
            file_url: String,
            quote_preview: String,
        }

        let tx = self.conn.transaction().map_err(|e| format!("tx payloads: {e}"))?;
        let mut repaired = 0usize;
        let mut cleaned_thumbs = 0usize;

        let candidates: Vec<PayloadRow> = {
            let mut st = tx
                .prepare(
                    "SELECT conv_id, msg_id, content, thumb_url, file_url, msg_type
                     FROM messages
                     WHERE LTRIM(content) LIKE '{%'
                        OR (msg_type IN ('chat.recommended', 'chat.webcontent', 'chat.location.new')
                            AND file_url = ''
                            AND (content LIKE '%http://%' OR content LIKE '%https://%' OR msg_type = 'chat.location.new'))
                        OR (msg_type IN ('chat.photo', 'chat.doodle', 'chat.gif')
                            AND (thumb_url = '' OR file_url = '')
                            AND (thumb_url != '' OR file_url != '' OR content LIKE '%http://%' OR content LIKE '%https://%'))",
                )
                .map_err(|e| format!("prep payloads: {e}"))?;
            let rows = st
                .query_map([], |r| {
                    Ok(PayloadRow {
                        cid: r.get(0)?,
                        mid: r.get(1)?,
                        content: r.get(2)?,
                        thumb_url: r.get(3)?,
                        file_url: r.get(4)?,
                        msg_type: r.get(5)?,
                    })
                })
                .map_err(|e| format!("query payloads: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read payloads: {e}"))?
        };

        if !candidates.is_empty() {
            let mut upd = tx
                .prepare(
                    "UPDATE messages SET content = ?3, thumb_url = ?4, file_url = ?5 WHERE conv_id = ?1 AND msg_id = ?2",
                )
                .map_err(|e| format!("prep upd payloads: {e}"))?;
            for row in candidates {
                if let Some((nc, nt, nf)) = recover_message_row_payload(
                    &row.content,
                    &row.thumb_url,
                    &row.file_url,
                    &row.msg_type,
                ) {
                    upd.execute(params![row.cid, row.mid, nc, nt, nf])
                        .map_err(|e| format!("exec upd payload: {e}"))?;
                    repaired += 1;
                }
            }
        }

        // Cleanup pass for invalid thumb_url rows (dlfl.vn, .mp4, webpage URLs, local://photo/)
        // and leftover media/quote fields on recalled/deleted messages.
        let thumb_rows: Vec<ThumbAuditRow> = {
            let mut st = tx
                .prepare(
                    "SELECT conv_id, msg_id, msg_type, thumb_url, file_url, quote_preview
                     FROM messages
                     WHERE thumb_url != ''
                        OR file_url LIKE 'local://%'
                        OR (msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone')
                            AND (thumb_url != '' OR file_url != '' OR quote_preview != ''))",
                )
                .map_err(|e| format!("prep thumb cleanup: {e}"))?;
            let rows = st
                .query_map([], |r| {
                    Ok(ThumbAuditRow {
                        cid: r.get(0)?,
                        mid: r.get(1)?,
                        msg_type: r.get(2)?,
                        thumb_url: r.get(3)?,
                        file_url: r.get(4)?,
                        quote_preview: r.get(5)?,
                    })
                })
                .map_err(|e| format!("query thumb cleanup: {e}"))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("read thumb cleanup: {e}"))?
        };

        if !thumb_rows.is_empty() {
            let mut upd = tx
                .prepare(
                    "UPDATE messages SET thumb_url = ?3, file_url = ?4, quote_preview = ?5 WHERE conv_id = ?1 AND msg_id = ?2",
                )
                .map_err(|e| format!("prep upd thumb cleanup: {e}"))?;
            for row in thumb_rows {
                let is_recalled = matches!(
                    row.msg_type.as_str(),
                    "chat.undo" | "chat.delete" | "chat.delete.everyone"
                );
                let new_file = if is_recalled || row.file_url.trim().starts_with("local://") {
                    ""
                } else {
                    row.file_url.as_str()
                };
                let new_thumb = if is_recalled
                    || (!row.thumb_url.is_empty()
                        && !is_valid_thumb_url_for_msg(&row.msg_type, &row.thumb_url, new_file))
                {
                    ""
                } else {
                    row.thumb_url.as_str()
                };
                let new_quote = if is_recalled {
                    ""
                } else {
                    row.quote_preview.as_str()
                };
                if new_thumb != row.thumb_url
                    || new_file != row.file_url
                    || new_quote != row.quote_preview
                {
                    upd.execute(params![row.cid, row.mid, new_thumb, new_file, new_quote])
                        .map_err(|e| format!("exec upd thumb cleanup: {e}"))?;
                    cleaned_thumbs += 1;
                }
            }
        }

        tx.commit().map_err(|e| format!("commit payloads: {e}"))?;
        stats.repaired_payloads += repaired;
        stats.cleaned_bad_thumbs += cleaned_thumbs;
        Ok(())
    }

    /// Idempotent startup SQLite auto-repair & migration (version-gated via `kv.repair_schema_version`):
    /// 1) Canonicalizes `"u<>=6 digits>"` IDs and merges duplicate `(peer_id, is_group)` conversations losslessly.
    /// 2) Rescues orphan messages whose `conv_id` lacks a row in `conversations`.
    /// 3) Deduplicates stale `(conv_id, cli_msg_id)` shadow rows safely.
    /// 4) Recovers missing `thumb_url`/`file_url`/readable `content` (including `chat.location.new` coords)
    ///    and clears invalid `thumb_url` rows (`dlfl.vn`, `.mp4`, webpage URLs, `local://photo/`).
    /// 5) Backfills missing sender names, reconciles timestamps & unread counts, and prunes empty unnamed stubs.
    pub fn repair_and_migrate_db(&mut self) -> DbRepairStats {
        let mut stats = DbRepairStats::default();
        if self.get_kv(REPAIR_SCHEMA_VERSION_KEY).as_deref() == Some(CURRENT_REPAIR_SCHEMA_VERSION) {
            return stats;
        }

        let mut all_ok = true;
        if let Err(e) = self.repair_step_merge_and_rescue_tx(&mut stats) {
            eprintln!("[LVZ] DB repair step 1 (merge/rescue) rolled back: {e}");
            all_ok = false;
        }
        if let Err(e) = self.repair_step_dedupe_cli_msg_id_tx(&mut stats) {
            eprintln!("[LVZ] DB repair step 2 (dedupe) rolled back: {e}");
            all_ok = false;
        }
        if let Err(e) = self.repair_step_payloads_and_thumbs_tx(&mut stats) {
            eprintln!("[LVZ] DB repair step 3 (payloads/thumbs) rolled back: {e}");
            all_ok = false;
        }

        stats.backfilled_senders = self.backfill_missing_sender_names();
        self.reconcile_conversation_timestamps();
        self.reconcile_unread_counts();
        self.prune_ghost_conversations();
        if all_ok {
            let _ = self.set_kv(REPAIR_SCHEMA_VERSION_KEY, CURRENT_REPAIR_SCHEMA_VERSION);
        }
        stats
    }

    pub fn delete_message_local(&self, conv_id: &str, msg_id: &str, cli_msg_id: &str) -> bool {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        let cli = cli_msg_id.trim();
        if cid.is_empty() || (mid.is_empty() && cli.is_empty()) {
            return false;
        }
        let deleted = if !mid.is_empty() && !cli.is_empty() {
            self.conn
                .execute(
                    "DELETE FROM messages WHERE conv_id = ?1 AND (msg_id = ?2 OR cli_msg_id = ?3)",
                    params![cid, mid, cli],
                )
                .unwrap_or(0)
        } else if !mid.is_empty() {
            self.conn
                .execute(
                    "DELETE FROM messages WHERE conv_id = ?1 AND msg_id = ?2",
                    params![cid, mid],
                )
                .unwrap_or(0)
        } else {
            self.conn
                .execute(
                    "DELETE FROM messages WHERE conv_id = ?1 AND cli_msg_id = ?2",
                    params![cid, cli],
                )
                .unwrap_or(0)
        };
        if deleted > 0 {
            self.reconcile_single_conv_after_delete(cid);
        }
        deleted > 0
    }

    pub fn search_messages_in_conv(
        &self,
        conv_id: &str,
        query: &str,
        media_filter: Option<ConvMediaKind>,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, String> {
        let matcher = TextQueryMatcher::new(query);
        let cap = limit.max(1);
        let (primary, alt) = conv_id_variants(conv_id);
        let cid_cond = if alt.is_some() {
            "conv_id IN (?1, ?2)"
        } else {
            "conv_id = ?1"
        };
        let media_cond = media_filter
            .map(|kind| format!("AND {}", media_kind_sql_cond(kind, "")))
            .unwrap_or_default();
        let sql = format!(
            "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
             FROM messages
             WHERE {cid_cond} {media_cond}
             ORDER BY timestamp_ms DESC,
                      CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                      msg_id DESC"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prep search_in_conv: {e}"))?;
        let mut rows = if let Some(alt_id) = alt {
            stmt.query(params![primary, alt_id])
        } else {
            stmt.query(params![primary])
        }
        .map_err(|e| format!("query search_in_conv: {e}"))?;

        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step search_in_conv: {e}"))? {
            let msg_type = row_ref_str(row, 12);
            let content = row_ref_str(row, 5);
            let thumb_url = row_ref_str(row, 6);
            let file_url = row_ref_str(row, 7);
            if let Some(kind) = media_filter {
                if !msg_matches_media_kind_fields(msg_type, content, thumb_url, file_url, kind) {
                    continue;
                }
            }
            if !matcher.is_empty() {
                let sender_name = row_ref_str(row, 4);
                let quote_preview = row_ref_str(row, 8);
                let matched = content_matches_query(content, &matcher)
                    || matcher.matches(sender_name)
                    || matcher.matches(file_url)
                    || matcher.matches(thumb_url)
                    || matcher.matches(quote_preview);
                if !matched {
                    continue;
                }
            }
            if let Ok(m) = read_chat_message_row(row) {
                out.push(m);
                if out.len() >= cap {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn search_global(
        &self,
        query: &str,
        scope: GlobalSearchScope,
        limit: usize,
    ) -> Result<(Vec<Conversation>, Vec<SearchHit>), String> {
        let matcher = TextQueryMatcher::new(query);
        let cap = limit.max(1);
        let mut matched_convs = Vec::new();

        if matches!(scope, GlobalSearchScope::All | GlobalSearchScope::Conversations)
            && !matcher.is_empty()
        {
            for conv in self.load_conversations()? {
                if matcher.matches(&conv.name) || matcher.matches(&conv.peer_id) {
                    matched_convs.push(conv);
                    if matched_convs.len() >= cap.min(30) {
                        break;
                    }
                }
            }
        }

        if scope == GlobalSearchScope::Conversations {
            return Ok((matched_convs, Vec::new()));
        }
        if matcher.is_empty()
            && !matches!(
                scope,
                GlobalSearchScope::Media | GlobalSearchScope::Files | GlobalSearchScope::Links
            )
        {
            return Ok((matched_convs, Vec::new()));
        }

        let scope_where = match scope {
            GlobalSearchScope::Media => {
                format!("WHERE {}", media_kind_sql_cond(ConvMediaKind::PhotoVideo, "m."))
            }
            GlobalSearchScope::Files => {
                format!("WHERE {}", media_kind_sql_cond(ConvMediaKind::File, "m."))
            }
            GlobalSearchScope::Links => {
                format!("WHERE {}", media_kind_sql_cond(ConvMediaKind::Link, "m."))
            }
            GlobalSearchScope::Messages | GlobalSearchScope::All => String::new(),
            GlobalSearchScope::Conversations => return Ok((matched_convs, Vec::new())),
        };
        let sql_limit: i64 = if matcher.is_empty() {
            (cap.saturating_mul(4)).max(400) as i64
        } else {
            (cap.saturating_mul(100)).clamp(5000, 20_000) as i64
        };
        let sql = format!(
            "SELECT m.msg_id, m.cli_msg_id, m.conv_id, m.sender_id, m.sender_name, m.content,
                    m.thumb_url, m.file_url, m.quote_preview, m.reactions, m.timestamp_ms, m.is_self, m.msg_type,
                    COALESCE(NULLIF(c.name, ''), m.conv_id) AS conv_name,
                    COALESCE(c.is_group, 0) AS is_group
             FROM messages m
             LEFT JOIN conversations c ON c.id = m.conv_id
             {scope_where}
             ORDER BY m.timestamp_ms DESC,
                      CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                      m.msg_id DESC
             LIMIT ?1"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prep search_global: {e}"))?;
        let mut rows = stmt
            .query(params![sql_limit])
            .map_err(|e| format!("query search_global: {e}"))?;
        let mut hits = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step search_global: {e}"))? {
            let msg_type = row_ref_str(row, 12);
            let content = row_ref_str(row, 5);
            let thumb_url = row_ref_str(row, 6);
            let file_url = row_ref_str(row, 7);
            match scope {
                GlobalSearchScope::Media => {
                    if !msg_matches_media_kind_fields(
                        msg_type,
                        content,
                        thumb_url,
                        file_url,
                        ConvMediaKind::PhotoVideo,
                    ) {
                        continue;
                    }
                }
                GlobalSearchScope::Files => {
                    if !msg_matches_media_kind_fields(
                        msg_type,
                        content,
                        thumb_url,
                        file_url,
                        ConvMediaKind::File,
                    ) {
                        continue;
                    }
                }
                GlobalSearchScope::Links => {
                    if !msg_matches_media_kind_fields(
                        msg_type,
                        content,
                        thumb_url,
                        file_url,
                        ConvMediaKind::Link,
                    ) {
                        continue;
                    }
                }
                GlobalSearchScope::Messages | GlobalSearchScope::All => {}
                GlobalSearchScope::Conversations => break,
            }
            if !matcher.is_empty() {
                let sender_name = row_ref_str(row, 4);
                let quote_preview = row_ref_str(row, 8);
                let matched = content_matches_query(content, &matcher)
                    || matcher.matches(sender_name)
                    || matcher.matches(file_url)
                    || matcher.matches(thumb_url)
                    || matcher.matches(quote_preview);
                if !matched {
                    continue;
                }
            }
            let Ok(msg) = read_chat_message_row(row) else {
                continue;
            };
            let conv_name: String = row.get(13).unwrap_or_else(|_| msg.conv_id.clone());
            let is_group = row.get::<_, i32>(14).unwrap_or(0) != 0;
            hits.push(SearchHit {
                conv_id: msg.conv_id.clone(),
                conv_name,
                is_group,
                msg,
            });
            if hits.len() >= cap {
                break;
            }
        }
        Ok((matched_convs, hits))
    }

    pub fn load_messages_around(
        &self,
        conv_id: &str,
        target_msg_id: &str,
        target_ts: i64,
        half_window: usize,
    ) -> Result<Vec<ChatMessage>, String> {
        let (primary, alt) = conv_id_variants(conv_id);
        let half = half_window.max(1) as i64;
        let resolved_ts = if target_ts > 0 {
            target_ts
        } else {
            self.find_message_by_id_or_cli(conv_id, target_msg_id, target_msg_id)
                .map(|m| m.timestamp_ms)
                .unwrap_or(0)
        };

        let mut combined = Vec::new();
        let mut seen = HashSet::new();
        if let Some(ref alt_id) = alt {
            let mut before_stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id IN (?1, ?2) AND timestamp_ms <= ?3
                     ORDER BY timestamp_ms DESC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                              msg_id DESC
                     LIMIT ?4",
                )
                .map_err(|e| format!("prep load_around_before: {e}"))?;
            for m in before_stmt
                .query_map(params![primary, alt_id, resolved_ts, half], read_chat_message_row)
                .map_err(|e| format!("query load_around_before: {e}"))?
                .flatten()
            {
                if seen.insert(m.msg_id.clone()) {
                    combined.push(m);
                }
            }

            let mut after_stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id IN (?1, ?2) AND timestamp_ms > ?3
                     ORDER BY timestamp_ms ASC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END ASC,
                              msg_id ASC
                     LIMIT ?4",
                )
                .map_err(|e| format!("prep load_around_after: {e}"))?;
            for m in after_stmt
                .query_map(params![primary, alt_id, resolved_ts, half], read_chat_message_row)
                .map_err(|e| format!("query load_around_after: {e}"))?
                .flatten()
            {
                if seen.insert(m.msg_id.clone()) {
                    combined.push(m);
                }
            }
        } else {
            let mut before_stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id = ?1 AND timestamp_ms <= ?2
                     ORDER BY timestamp_ms DESC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                              msg_id DESC
                     LIMIT ?3",
                )
                .map_err(|e| format!("prep load_around_before: {e}"))?;
            for m in before_stmt
                .query_map(params![primary, resolved_ts, half], read_chat_message_row)
                .map_err(|e| format!("query load_around_before: {e}"))?
                .flatten()
            {
                if seen.insert(m.msg_id.clone()) {
                    combined.push(m);
                }
            }

            let mut after_stmt = self
                .conn
                .prepare(
                    "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                     FROM messages
                     WHERE conv_id = ?1 AND timestamp_ms > ?2
                     ORDER BY timestamp_ms ASC,
                              CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END ASC,
                              msg_id ASC
                     LIMIT ?3",
                )
                .map_err(|e| format!("prep load_around_after: {e}"))?;
            for m in after_stmt
                .query_map(params![primary, resolved_ts, half], read_chat_message_row)
                .map_err(|e| format!("query load_around_after: {e}"))?
                .flatten()
            {
                if seen.insert(m.msg_id.clone()) {
                    combined.push(m);
                }
            }
        }

        if !target_msg_id.trim().is_empty() {
            if let Some(target_msg) =
                self.find_message_by_id_or_cli(conv_id, target_msg_id, target_msg_id)
            {
                if seen.insert(target_msg.msg_id.clone()) {
                    combined.push(target_msg);
                }
            }
        }

        combined.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| compare_zalo_msg_id(&a.msg_id, &b.msg_id))
        });
        Ok(combined)
    }

    pub fn load_conv_media(
        &self,
        conv_id: &str,
        kind: ConvMediaKind,
        limit: usize,
    ) -> Result<Vec<ChatMessage>, String> {
        let cap = limit.max(1);
        let (primary, alt) = conv_id_variants(conv_id);
        let cid_cond = if alt.is_some() {
            "conv_id IN (?1, ?2)"
        } else {
            "conv_id = ?1"
        };
        let type_cond = media_kind_sql_cond(kind, "");
        let sql = format!(
            "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
             FROM messages
             WHERE {cid_cond} AND {type_cond}
             ORDER BY timestamp_ms DESC,
                      CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                      msg_id DESC"
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(|e| format!("prep load_conv_media: {e}"))?;
        let mut rows = if let Some(alt_id) = alt {
            stmt.query(params![primary, alt_id])
        } else {
            stmt.query(params![primary])
        }
        .map_err(|e| format!("query load_conv_media: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step load_conv_media: {e}"))? {
            let msg_type = row_ref_str(row, 12);
            let content = row_ref_str(row, 5);
            let thumb_url = row_ref_str(row, 6);
            let file_url = row_ref_str(row, 7);
            if msg_matches_media_kind_fields(msg_type, content, thumb_url, file_url, kind) {
                if let Ok(m) = read_chat_message_row(row) {
                    out.push(m);
                    if out.len() >= cap {
                        break;
                    }
                }
            }
        }
        Ok(out)
    }
}

fn media_kind_sql_cond(kind: ConvMediaKind, p: &str) -> String {
    match kind {
        ConvMediaKind::PhotoVideo => format!(
            "({p}thumb_url != '' OR {p}file_url != '') AND (LOWER({p}msg_type) IN ('chat.photo', 'chat.doodle', 'chat.gif', 'chat.video.msg', 'chat.video.live.msg', 'chat.video', 'photo', 'video') OR LOWER({p}msg_type) LIKE 'chat.photo.%' OR LOWER({p}msg_type) LIKE 'chat.video.%')"
        ),
        ConvMediaKind::File => format!("{p}msg_type IN ('share.file', 'chat.file')"),
        ConvMediaKind::Link => format!(
            "{p}msg_type IN ('chat.recommended', 'webchat', 'chat.webcontent') AND ({p}file_url LIKE 'http://%' OR {p}file_url LIKE 'https://%' OR {p}content LIKE '%http://%' OR {p}content LIKE '%https://%')"
        ),
        ConvMediaKind::Location => format!(
            "({p}msg_type = 'chat.location.new' OR {p}file_url LIKE '%google.%' OR {p}file_url LIKE '%goo.gl%' OR {p}file_url LIKE '%osm.org%' OR {p}file_url LIKE '%openstreetmap.org%' OR {p}content LIKE '%google.%' OR {p}content LIKE '%goo.gl%' OR {p}content LIKE '%osm.org%' OR {p}content LIKE '%openstreetmap.org%')"
        ),
    }
}

fn clean_http_url_opt(raw: &str) -> String {
    let s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ',' | ';'));
    if s.starts_with("https://") || s.starts_with("http://") {
        s.to_string()
    } else if s.starts_with("//") && s.len() > 2 {
        format!("https:{s}")
    } else {
        String::new()
    }
}

fn extract_first_url_from_text(raw: &str) -> String {
    for tok in raw.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\')) {
        let u = clean_http_url_opt(tok);
        if u.starts_with("http://") || u.starts_with("https://") {
            return u;
        }
    }
    String::new()
}

fn is_photo_or_gif_msg_type(msg_type: &str) -> bool {
    matches!(msg_type, "chat.photo" | "chat.doodle" | "chat.gif" | "photo")
        || msg_type.starts_with("chat.photo.")
}

fn is_known_webpage_host(host: &str) -> bool {
    const WEBPAGE_HOSTS: &[&str] = &[
        "facebook.com",
        "fb.com",
        "fb.watch",
        "x.com",
        "twitter.com",
        "t.co",
        "youtube.com",
        "youtu.be",
        "tiktok.com",
        "instagram.com",
        "threads.net",
        "reddit.com",
        "linkedin.com",
        "github.com",
        "zalo.me",
        "google.com",
        "docs.google.com",
        "drive.google.com",
        "maps.google.com",
    ];
    WEBPAGE_HOSTS.iter().any(|&h| {
        host == h
            || (host.len() > h.len()
                && host.ends_with(h)
                && host.as_bytes()[host.len() - h.len() - 1] == b'.')
    })
}

fn path_has_explicit_image_ext(path: &str) -> bool {
    let clean = path.trim_end_matches('/');
    let Some(last) = clean.rsplit('/').next() else {
        return false;
    };
    let Some((_, ext)) = last.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "gif" | "jxl" | "bmp" | "avif" | "ico"
    )
}

/// Validates that `thumb_url` is a safe image URL appropriate for `msg_type`
/// (rejecting `local://`, `dlfl.vn`/file hosts, `.mp4`/non-image extensions, and webpage URLs
/// or `thumb_url == file_url` on non-photo/GIF messages).
pub(crate) fn is_valid_thumb_url_for_msg(msg_type: &str, thumb_url: &str, file_url: &str) -> bool {
    let t = thumb_url.trim();
    if t.is_empty() {
        return false;
    }
    if matches!(msg_type, "chat.undo" | "chat.delete" | "chat.delete.everyone") {
        return false;
    }
    if !crate::url_guard::is_valid_image_url(t) {
        return false;
    }
    if !is_photo_or_gif_msg_type(msg_type) {
        let f = file_url.trim();
        if !f.is_empty() && t == f {
            return false;
        }
        if let Ok(parsed) = url::Url::parse(t) {
            if let Some(raw_host) = parsed.host_str() {
                let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
                if is_known_webpage_host(&host) && !path_has_explicit_image_ext(parsed.path()) {
                    return false;
                }
            }
        }
    }
    true
}

/// Parses a JSON number OR numeric string as a finite `f64`.
pub(crate) fn json_val_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn parse_nested_json_obj(v: &Value) -> Option<Value> {
    match v {
        Value::Object(_) => Some(v.clone()),
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{') {
                serde_json::from_str::<Value>(t).ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn extract_lat_lon_from_layer(layer: &Value) -> Option<(f64, f64)> {
    let lat = layer
        .get("lat")
        .or_else(|| layer.get("latitude"))
        .or_else(|| layer.get("LAT"))
        .or_else(|| layer.get("Latitude"))
        .and_then(json_val_f64);
    let lon = layer
        .get("lo")
        .or_else(|| layer.get("lon"))
        .or_else(|| layer.get("lng"))
        .or_else(|| layer.get("longitude"))
        .or_else(|| layer.get("LON"))
        .or_else(|| layer.get("LNG"))
        .or_else(|| layer.get("Longitude"))
        .and_then(json_val_f64);
    if let (Some(la), Some(lo)) = (lat, lon) {
        if crate::map_view::is_valid_lat_lon(la, lo) {
            return Some((la, lo));
        }
    }
    None
}

/// Extracts `(lat, lon)` from a JSON object, supporting numeric and stringified coordinates,
/// `lat`/`latitude` + `lo`/`lon`/`lng`/`longitude`, and nested `params`/`location`/`geo`/`coord`/`coords`.
pub(crate) fn extract_json_lat_lon(obj: &Value) -> Option<(f64, f64)> {
    if let Some(pair) = extract_lat_lon_from_layer(obj) {
        return Some(pair);
    }
    for sub_key in ["location", "geo", "coord", "coords", "params"] {
        if let Some(sub) = obj.get(sub_key).and_then(parse_nested_json_obj) {
            if let Some(pair) = extract_lat_lon_from_layer(&sub) {
                return Some(pair);
            }
            if sub_key == "params" {
                for nested_key in ["location", "geo", "coord", "coords"] {
                    if let Some(deep) = sub.get(nested_key).and_then(parse_nested_json_obj) {
                        if let Some(pair) = extract_lat_lon_from_layer(&deep) {
                            return Some(pair);
                        }
                    }
                }
            }
        }
    }
    None
}

fn recover_message_row_payload(
    content: &str,
    thumb_url: &str,
    file_url: &str,
    msg_type: &str,
) -> Option<(String, String, String)> {
    let mut new_content = content.to_string();
    let mut new_thumb = if is_valid_thumb_url_for_msg(msg_type, thumb_url, file_url) {
        thumb_url.to_string()
    } else {
        String::new()
    };
    let mut new_file = if file_url.trim().starts_with("local://") {
        String::new()
    } else {
        file_url.to_string()
    };

    let is_photo_gif = is_photo_or_gif_msg_type(msg_type);
    let trimmed = content.trim();
    if trimmed.starts_with('{') {
        if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
            let params_obj = obj.get("params").and_then(parse_nested_json_obj);
            let get_s = |keys: &[&str]| -> String {
                for layer in [Some(&obj), params_obj.as_ref()].into_iter().flatten() {
                    for &k in keys {
                        if let Some(v) = layer.get(k).and_then(|v| v.as_str()) {
                            let t = v.trim();
                            if !t.is_empty() {
                                return t.to_string();
                            }
                        }
                    }
                }
                String::new()
            };
            let get_u = |keys: &[&str]| -> String {
                for layer in [Some(&obj), params_obj.as_ref()].into_iter().flatten() {
                    for &k in keys {
                        if let Some(v) = layer.get(k).and_then(|v| v.as_str()) {
                            let u = clean_http_url_opt(v);
                            if !u.is_empty() {
                                return u;
                            }
                        }
                    }
                }
                String::new()
            };

            if new_file.is_empty() {
                new_file = get_u(&["hdUrl", "oriUrl", "href", "url", "src_url", "normalUrl"]);
            }
            if new_thumb.is_empty() {
                let thumb_keys: &[&str] = if is_photo_gif {
                    &["thumb", "thumbUrl", "hdThumb", "normalUrl", "oriUrl"]
                } else {
                    &["thumb", "thumbUrl", "hdThumb"]
                };
                for layer in [Some(&obj), params_obj.as_ref()].into_iter().flatten() {
                    let mut found = String::new();
                    for &k in thumb_keys {
                        if let Some(v) = layer.get(k).and_then(|v| v.as_str()) {
                            let u = clean_http_url_opt(v);
                            if is_valid_thumb_url_for_msg(msg_type, &u, &new_file) {
                                found = u;
                                break;
                            }
                        }
                    }
                    if !found.is_empty() {
                        new_thumb = found;
                        break;
                    }
                }
            }
            if msg_type == "chat.sticker" && new_thumb.is_empty() {
                if let Some(sid) = obj
                    .get("id")
                    .or_else(|| obj.get("stickerId"))
                    .and_then(|v| v.as_i64())
                    .filter(|&v| v > 0)
                {
                    new_thumb = format!(
                        "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={sid}&size=130"
                    );
                }
            }
            if is_photo_gif {
                if new_thumb.is_empty() && is_valid_thumb_url_for_msg(msg_type, &new_file, &new_file) {
                    new_thumb = new_file.clone();
                }
                if new_file.is_empty() && !new_thumb.is_empty() {
                    new_file = new_thumb.clone();
                }
            }
            let title = get_s(&["title", "fileName", "file_name", "mediaTitle", "msg", "text"]);
            let desc = get_s(&["description", "desc"]);
            new_content = match msg_type {
                "chat.photo" | "chat.doodle" => {
                    if title.is_empty() {
                        "[Hình ảnh]".to_string()
                    } else {
                        format!("[Hình ảnh] {title}")
                    }
                }
                "chat.video.msg" | "chat.video.live.msg" => {
                    if title.is_empty() {
                        "[Video]".to_string()
                    } else {
                        format!("[Video] {title}")
                    }
                }
                "share.file" | "chat.file" => {
                    if title.is_empty() {
                        "[File đính kèm]".to_string()
                    } else {
                        format!("[File] {title}")
                    }
                }
                "chat.recommended" | "chat.webcontent" => {
                    crate::protocol::format_link_card_storage(&title, "", &desc, &new_file)
                }
                "chat.location.new" => {
                    if new_file.is_empty() {
                        if let Some((la, lo)) = extract_json_lat_lon(&obj) {
                            new_file = crate::map_view::google_maps_url(la, lo);
                        }
                    }
                    if title.is_empty() {
                        "[Vị trí]".to_string()
                    } else {
                        format!("[Vị trí] {title}")
                    }
                }
                "chat.sticker" => "[Sticker]".to_string(),
                _ => {
                    if !title.is_empty() {
                        title
                    } else if !desc.is_empty() {
                        desc
                    } else if !new_file.is_empty() {
                        new_file.clone()
                    } else {
                        content.to_string()
                    }
                }
            };
        }
    } else if matches!(msg_type, "chat.recommended" | "chat.webcontent") && new_file.is_empty() {
        let extracted = extract_first_url_from_text(content);
        if !extracted.is_empty() {
            new_file = extracted;
        }
    } else if msg_type == "chat.location.new" && new_file.is_empty() {
        if let Some(coords) = crate::map_view::extract_map_coords(msg_type, content, &new_file) {
            new_file = crate::map_view::google_maps_url(coords.lat, coords.lon);
        } else if let Some(brace) = content.find('{') {
            if let Ok(v) = serde_json::from_str::<Value>(&content[brace..]) {
                if let Some((la, lo)) = extract_json_lat_lon(&v) {
                    new_file = crate::map_view::google_maps_url(la, lo);
                }
            }
        }
    } else if is_photo_gif {
        if new_thumb.is_empty() && is_valid_thumb_url_for_msg(msg_type, &new_file, &new_file) {
            new_thumb = new_file.clone();
        } else if new_file.is_empty() && !new_thumb.is_empty() {
            new_file = new_thumb.clone();
        } else if new_thumb.is_empty() && new_file.is_empty() {
            let extracted = extract_first_url_from_text(content);
            if !extracted.is_empty() {
                if is_valid_thumb_url_for_msg(msg_type, &extracted, &extracted) {
                    new_thumb = extracted.clone();
                }
                new_file = extracted;
            }
        }
    }

    if !new_thumb.is_empty() && !is_valid_thumb_url_for_msg(msg_type, &new_thumb, &new_file) {
        new_thumb.clear();
    }

    if new_content != content || new_thumb != thumb_url || new_file != file_url {
        Some((new_content, new_thumb, new_file))
    } else {
        None
    }
}

fn read_chat_message_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChatMessage> {
    Ok(ChatMessage {
        msg_id: r.get(0)?,
        cli_msg_id: r.get(1)?,
        conv_id: r.get(2)?,
        sender_id: r.get(3)?,
        sender_name: r.get(4)?,
        content: r.get(5)?,
        thumb_url: r.get(6)?,
        file_url: r.get(7)?,
        quote_preview: r.get(8)?,
        reactions: r.get(9)?,
        timestamp_ms: r.get(10)?,
        is_self: r.get::<_, i32>(11)? != 0,
        msg_type: r.get(12)?,
    })
}

fn msg_matches_media_kind_fields(
    msg_type: &str,
    content: &str,
    thumb_url: &str,
    file_url: &str,
    kind: ConvMediaKind,
) -> bool {
    match kind {
        ConvMediaKind::PhotoVideo => {
            if thumb_url.trim().is_empty() && file_url.trim().is_empty() {
                return false;
            }
            let mt = msg_type.trim().to_ascii_lowercase();
            matches!(
                mt.as_str(),
                "chat.photo"
                    | "chat.doodle"
                    | "chat.gif"
                    | "chat.video.msg"
                    | "chat.video.live.msg"
                    | "chat.video"
                    | "photo"
                    | "video"
            ) || mt.starts_with("chat.photo.")
                || mt.starts_with("chat.video.")
        }
        ConvMediaKind::File => matches!(msg_type, "share.file" | "chat.file"),
        ConvMediaKind::Location => {
            msg_type == "chat.location.new"
                || crate::map_view::extract_map_coords(msg_type, content, file_url).is_some()
        }
        ConvMediaKind::Link => {
            let is_loc = msg_type == "chat.location.new"
                || crate::map_view::extract_map_coords(msg_type, content, file_url).is_some();
            if is_loc {
                return false;
            }
            if msg_type == "chat.recommended" {
                let is_call_or_card =
                    content.starts_with("[Cuộc gọi") || content.starts_with("[Danh thiếp");
                let fu = file_url.trim();
                let has_http = fu.starts_with("https://")
                    || fu.starts_with("http://")
                    || content.contains("https://")
                    || content.contains("http://");
                return !is_call_or_card && has_http;
            }
            matches!(msg_type, "webchat" | "chat.webcontent")
                && (file_url.starts_with("https://")
                    || file_url.starts_with("http://")
                    || content.contains("https://")
                    || content.contains("http://"))
        }
    }
}

#[allow(dead_code)]
pub fn msg_matches_media_kind(m: &ChatMessage, kind: ConvMediaKind) -> bool {
    msg_matches_media_kind_fields(&m.msg_type, &m.content, &m.thumb_url, &m.file_url, kind)
}

#[cfg(test)]
mod tests {
    use super::{sanitize_profile_name, Storage};
    use crate::models::{
        ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope, PinnedMessage,
    };
    use std::path::Path;

    #[test]
    fn sanitize_profile_filters_unsafe_and_default() {
        assert_eq!(sanitize_profile_name(""), None);
        assert_eq!(sanitize_profile_name("  default  "), None);
        assert_eq!(sanitize_profile_name("Default"), None);
        assert_eq!(sanitize_profile_name("acc_2-work"), Some("acc_2-work".to_string()));
        assert_eq!(sanitize_profile_name("../evil/acc 3"), Some("evilacc3".to_string()));
    }

    #[test]
    fn profile_data_dir_isolates_subdirectories() {
        let root = Path::new(r"C:\app\data");
        assert_eq!(Storage::data_dir_for_profile(root, None), Path::new(r"C:\app\data"));
        assert_eq!(
            Storage::data_dir_for_profile(root, Some("default")),
            Path::new(r"C:\app\data")
        );
        assert_eq!(
            Storage::data_dir_for_profile(root, Some("acc2")),
            Path::new(r"C:\app\data\profiles\acc2")
        );
    }

    #[test]
    fn insert_message_preserves_sprite_and_sender_name() {
        let st = Storage::open_in_memory().expect("in-memory sqlite");
        let animated = ChatMessage {
            msg_id: "m1".to_string(),
            cli_msg_id: "c1".to_string(),
            conv_id: "g10".to_string(),
            sender_id: "u2".to_string(),
            sender_name: "Alice".to_string(),
            content: "[Sticker]".to_string(),
            thumb_url: "https://cdn/sprite.png#frames=3&dur=300".to_string(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "chat.sticker".to_string(),
        };
        st.insert_message(&animated).unwrap();

        let static_overwrite = ChatMessage {
            sender_name: String::new(),
            thumb_url: "https://cdn/static.png".to_string(),
            ..animated.clone()
        };
        st.insert_message(&static_overwrite).unwrap();

        let got = st.get_message("g10", "m1").expect("msg exists");
        assert_eq!(got.thumb_url, "https://cdn/sprite.png#frames=3&dur=300");
        assert_eq!(got.sender_name, "Alice");
    }

    #[test]
    fn reconcile_preserves_empty_conv_preview_updates_active_and_keeps_cloud_label() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "u1".to_string(),
                peer_id: "1".to_string(),
                name: "Friend No Msgs".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: "server preview".to_string(),
                last_ts: 9999999,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "cloud1".to_string(),
                peer_id: "cloud1".to_string(),
                name: "Cloud của tôi".to_string(),
                is_group: false,
                is_pinned: true,
                last_message: "Lưu trữ đám mây cá nhân".to_string(),
                last_ts: 0,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "g2".to_string(),
                peer_id: "2".to_string(),
                name: "Group Two".to_string(),
                is_group: true,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 100,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        st.insert_message(&ChatMessage {
            msg_id: "gm1".to_string(),
            cli_msg_id: "gc1".to_string(),
            conv_id: "g2".to_string(),
            sender_id: "1".to_string(),
            sender_name: "A".to_string(),
            content: "Latest msg".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 5000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        st.reconcile_conversation_timestamps();
        let convs = st.load_conversations().unwrap();
        // P2-8: Conversations with 0 cached messages must preserve their server preview metadata.
        let u1 = convs.iter().find(|c| c.id == "u1").unwrap();
        assert_eq!(u1.last_ts, 9999999);
        assert_eq!(u1.last_message, "server preview");

        let cl = convs.iter().find(|c| c.id == "cloud1").unwrap();
        assert_eq!(cl.last_message, "Lưu trữ đám mây cá nhân");

        let g2 = convs.iter().find(|c| c.id == "g2").unwrap();
        assert_eq!(g2.last_ts, 5000);
        assert_eq!(g2.last_message, "Latest msg");
    }

    #[test]
    fn compare_zalo_msg_ids_numerically() {
        use super::compare_zalo_msg_id;
        use std::cmp::Ordering;

        assert_eq!(compare_zalo_msg_id("", "0"), Ordering::Equal);
        assert_eq!(compare_zalo_msg_id("0", "1"), Ordering::Less);
        assert_eq!(compare_zalo_msg_id("8563924954941", "8447214645412"), Ordering::Greater);
        assert_eq!(compare_zalo_msg_id("100", "20"), Ordering::Greater);
    }

    #[test]
    fn last_seen_reconciles_cross_device_unread_counts() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[Conversation {
            id: "u1".to_string(),
            peer_id: "u1".to_string(),
            name: "Peer".to_string(),
            is_group: false,
            is_pinned: false,
            last_message: String::new(),
            last_ts: 0,
            unread_count: 0,
            avatar_url: String::new(),
        }])
        .unwrap();

        for (mid, is_self, ts) in [("100", false, 1000), ("200", false, 2000), ("300", true, 3000)] {
            st.insert_message(&ChatMessage {
                msg_id: mid.to_string(),
                cli_msg_id: mid.to_string(),
                conv_id: "u1".to_string(),
                sender_id: if is_self { "self".to_string() } else { "u1".to_string() },
                sender_name: "Peer".to_string(),
                content: "msg".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: ts,
                is_self,
                msg_type: "webchat".to_string(),
            })
            .unwrap();
        }

        st.update_last_seen_msg_id("u1", "100");
        st.reconcile_unread_counts();
        assert_eq!(st.get_conversation("u1").unwrap().unread_count, 1);

        st.update_last_seen_msg_id("u1", "200");
        st.reconcile_unread_counts();
        assert_eq!(st.get_conversation("u1").unwrap().unread_count, 0);

        st.set_manual_unread_marks(&["u1".to_string()]);
        assert_eq!(st.get_conversation("u1").unwrap().unread_count, 1);

        st.clear_unread("u1").unwrap();
        assert_eq!(st.get_conversation("u1").unwrap().unread_count, 0);
    }

    #[test]
    fn user_profiles_backfill_empty_sender_names_and_queues_cap_pre_ids() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.insert_message(&ChatMessage {
            msg_id: "501".to_string(),
            cli_msg_id: "501".to_string(),
            conv_id: "g1".to_string(),
            sender_id: "u99".to_string(),
            sender_name: String::new(),
            content: "hello".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        st.upsert_user_profiles(&[("u99".to_string(), "Member 99".to_string(), "".to_string())])
            .unwrap();
        let fixed = st.backfill_missing_sender_names();
        assert_eq!(fixed, 1);
        assert_eq!(st.get_message("g1", "501").unwrap().sender_name, "Member 99");

        let deleted = st.mark_message_deleted("g1", "501").unwrap();
        assert_eq!(deleted.msg_type, "chat.delete");
        assert_eq!(deleted.content, "[Tin nhắn đã xóa]");

        for i in 1..=12 {
            st.record_queue_cursor("510_1", &format!("{}", 100 + i)).unwrap();
        }
        assert_eq!(st.get_queue_last_id("510_1").as_deref(), Some("112"));
        assert_eq!(st.get_queue_pre_ids("510_1").len(), 10);
        st.reset_all_queue_cursors().unwrap();
        assert_eq!(st.get_queue_last_id("510_1"), None);
        assert!(st.get_queue_pre_ids("510_1").is_empty());
    }

    #[test]
    fn prune_ghost_conversations_keeps_real_convs_and_removes_unnamed_empty_stubs() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.ensure_conversation_stub("g123", "123", true);
        st.ensure_conversation_stub("g789", "789", true);
        st.upsert_conversations(&[
            Conversation {
                id: "g456".to_string(),
                peer_id: "456".to_string(),
                name: "Dev Team".to_string(),
                is_group: true,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 0,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "c1".to_string(),
                peer_id: "c1".to_string(),
                name: "Cloud của tôi".to_string(),
                is_group: false,
                is_pinned: true,
                last_message: "Lưu trữ đám mây cá nhân".to_string(),
                last_ts: 0,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        let inserted = st
            .insert_messages_batch(&[
                ChatMessage {
                    msg_id: "1001".to_string(),
                    cli_msg_id: "1001".to_string(),
                    conv_id: "g789".to_string(),
                    sender_id: "u1".to_string(),
                    sender_name: "Bob".to_string(),
                    content: "Hello g789".to_string(),
                    thumb_url: String::new(),
                    file_url: String::new(),
                    quote_preview: String::new(),
                    reactions: String::new(),
                    timestamp_ms: 1700000000000,
                    is_self: false,
                    msg_type: "webchat".to_string(),
                },
                ChatMessage {
                    msg_id: "1002".to_string(),
                    cli_msg_id: "1002".to_string(),
                    conv_id: "g789".to_string(),
                    sender_id: "u2".to_string(),
                    sender_name: "Alice".to_string(),
                    content: "Reply".to_string(),
                    thumb_url: String::new(),
                    file_url: String::new(),
                    quote_preview: String::new(),
                    reactions: String::new(),
                    timestamp_ms: 1700000005000,
                    is_self: false,
                    msg_type: "webchat".to_string(),
                },
            ])
            .unwrap();
        assert_eq!(inserted, 2);

        let pruned = st.prune_ghost_conversations();
        assert_eq!(pruned, 1, "only unnamed empty g123 should be removed");
        assert!(st.get_conversation("g123").is_none());
        assert!(st.get_conversation("g456").is_some());
        assert!(st.get_conversation("g789").is_some());
        assert!(st.get_conversation("c1").is_some());
        assert_eq!(st.count_messages_for_conv("g789"), 2);
    }

    #[test]
    fn empty_msg_id_never_mutates_other_messages() {
        let st = Storage::open_in_memory().expect("in-memory sqlite");
        st.insert_message(&ChatMessage {
            msg_id: "5001".to_string(),
            cli_msg_id: String::new(),
            conv_id: "u1".to_string(),
            sender_id: "u1".to_string(),
            sender_name: "Alice".to_string(),
            content: "Keep me intact".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        assert!(st.get_message("u1", "").is_none());
        assert!(st.mark_message_deleted("u1", "").is_none());
        assert!(st.mark_message_undone("u1", "   ").is_none());
        assert!(st.update_message_thumb("u1", "", "https://bad.test").is_none());
        assert!(st.append_message_reaction("u1", "", "❤️").is_none());
        assert!(st.clear_message_reactions("u1", "").is_none());

        let intact = st.get_message("u1", "5001").unwrap();
        assert_eq!(intact.content, "Keep me intact");
        assert_eq!(intact.msg_type, "webchat");
    }

    #[test]
    fn server_echo_replaces_local_optimistic_message_by_cli_msg_id() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        let local = ChatMessage {
            msg_id: "local-1700000000123".to_string(),
            cli_msg_id: "1700000000123".to_string(),
            conv_id: "u1".to_string(),
            sender_id: "self".to_string(),
            sender_name: "Me".to_string(),
            content: "Hello server".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1700000000123,
            is_self: true,
            msg_type: "webchat".to_string(),
        };
        let other_local = ChatMessage {
            msg_id: "local-1700000000999".to_string(),
            cli_msg_id: "1700000000999".to_string(),
            conv_id: "u2".to_string(),
            ..local.clone()
        };
        st.insert_message(&local).unwrap();
        st.insert_message(&other_local).unwrap();
        assert_eq!(st.count_messages_for_conv("u1"), 1);
        assert_eq!(st.count_messages_for_conv("u2"), 1);

        let echo = ChatMessage {
            msg_id: "90012345".to_string(),
            ..local.clone()
        };
        st.insert_messages_batch(&[echo]).unwrap();
        assert_eq!(st.count_messages_for_conv("u1"), 1);
        assert_eq!(st.count_messages_for_conv("u2"), 1);
        assert!(st.get_message("u1", "local-1700000000123").is_none());
        assert!(st.get_message("u1", "90012345").is_some());
        assert!(st.get_message("u2", "local-1700000000999").is_some());
        assert_eq!(
            st.load_messages("u1", 10).unwrap()[0].msg_id,
            "90012345"
        );
    }

    #[test]
    fn append_reaction_is_idempotent_and_clear_removes() {
        let st = Storage::open_in_memory().expect("in-memory sqlite");
        st.insert_message(&ChatMessage {
            msg_id: "7001".to_string(),
            cli_msg_id: "7001".to_string(),
            conv_id: "u1".to_string(),
            sender_id: "u2".to_string(),
            sender_name: "Bob".to_string(),
            content: "Nice".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 2000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        let r1 = st.append_message_reaction("u1", "7001", "❤️").unwrap();
        assert_eq!(r1.reactions, "❤️");
        let r2 = st.append_message_reaction("u1", "7001", "❤️").unwrap();
        assert_eq!(r2.reactions, "❤️", "duplicate reaction must not repeat");
        let r3 = st.append_message_reaction("u1", "7001", "👍").unwrap();
        assert_eq!(r3.reactions, "❤️ 👍");

        let cleared = st.clear_message_reactions("u1", "7001").unwrap();
        assert_eq!(cleared.reactions, "");
    }

    #[test]
    fn clear_account_data_wipes_user_tables_and_keeps_imei() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.set_kv("imei", "device-imei-uuid").unwrap();
        st.set_kv("zpw_sek", "secret-cookie").unwrap();
        st.set_kv("uid", "1001").unwrap();
        st.set_pin_record_raw("sealed-pin-blob").unwrap();
        assert_eq!(st.get_pin_record_raw().as_deref(), Some("sealed-pin-blob"));
        st.record_queue_cursor("510_1", "999").unwrap();
        st.upsert_user_profiles(&[("1001".to_string(), "Alice".to_string(), "".to_string())])
            .unwrap();
        st.ensure_conversation_stub("u1", "1", false);
        st.insert_message(&ChatMessage {
            msg_id: "1".to_string(),
            cli_msg_id: "1".to_string(),
            conv_id: "u1".to_string(),
            sender_id: "1".to_string(),
            sender_name: "Alice".to_string(),
            content: "old".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        st.clear_account_data().unwrap();
        assert_eq!(st.get_kv("imei").as_deref(), Some("device-imei-uuid"));
        assert_eq!(st.get_kv("zpw_sek"), None);
        assert_eq!(st.get_kv("uid"), None);
        assert_eq!(st.get_pin_record_raw(), None);
        assert_eq!(st.get_queue_last_id("510_1"), None);
        assert!(st.load_conversations().unwrap().is_empty());
        assert_eq!(st.total_message_count(), 0);
        assert_eq!(st.get_user_name("1001"), None);
    }

    #[test]
    fn numeric_msg_id_filter_ignores_alphanumeric_prefixes_and_sorts_numerically() {
        let st = Storage::open_in_memory().expect("in-memory sqlite");
        for (mid, ts) in [("9abc", 1000), ("20", 1000), ("100", 1000)] {
            st.insert_message(&ChatMessage {
                msg_id: mid.to_string(),
                cli_msg_id: mid.to_string(),
                conv_id: "u1".to_string(),
                sender_id: "u1".to_string(),
                sender_name: "A".to_string(),
                content: mid.to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: ts,
                is_self: false,
                msg_type: "webchat".to_string(),
            })
            .unwrap();
        }

        let latest = st.get_latest_msg_ids_by_conv();
        assert_eq!(latest.get("u1").map(String::as_str), Some("100"));
        assert_eq!(st.get_oldest_msg_id("u1").as_deref(), Some("20"));

        let loaded: Vec<String> = st
            .load_messages("u1", 10)
            .unwrap()
            .into_iter()
            .map(|m| m.msg_id)
            .collect();
        assert_eq!(loaded, vec!["9abc", "20", "100"]);
    }

    #[test]
    fn search_in_conv_and_global_support_vietnamese_unicode_and_media_filters() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "u1".to_string(),
                peer_id: "u1".to_string(),
                name: "Đỗ Minh Khôi".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 1000,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "g2".to_string(),
                peer_id: "2".to_string(),
                name: "Nhóm Tài Liệu".to_string(),
                is_group: true,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 2000,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        let make_msg = |mid: &str, cid: &str, mtype: &str, content: &str, file_url: &str, ts: i64| ChatMessage {
            msg_id: mid.to_string(),
            cli_msg_id: mid.to_string(),
            conv_id: cid.to_string(),
            sender_id: "1".to_string(),
            sender_name: "Đạt".to_string(),
            content: content.to_string(),
            thumb_url: String::new(),
            file_url: file_url.to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: ts,
            is_self: false,
            msg_type: mtype.to_string(),
        };

        st.insert_messages_batch(&[
            make_msg("1", "u1", "webchat", "Họp ĐẠI HỘI ngày mai", "", 1000),
            make_msg("2", "u1", "share.file", "[File] Đề án 2026.pdf (1.2 MB)", "https://cdn.example/dean.pdf", 2000),
            make_msg("3", "g2", "chat.recommended", "Bài viết hay\n──\nGitHub", "https://github.com/xomno01/LVZ", 3000),
            make_msg("4", "g2", "chat.location.new", "[Vị trí] Đầm Sen", "https://maps.google.com/?q=10.768,106.636", 4000),
            make_msg("5", "u1", "chat.photo", "[Hình ảnh]", "https://cdn.example/photo.jpg", 5000),
        ])
        .unwrap();

        // Case-insensitive Vietnamese Unicode match in-conv ("đại hội" matches "ĐẠI HỘI")
        let in_hits = st.search_messages_in_conv("u1", "đại hội", None, 50).unwrap();
        assert_eq!(in_hits.len(), 1);
        assert_eq!(in_hits[0].msg_id, "1");

        // In-conv search with media filter
        let in_file = st
            .search_messages_in_conv("u1", "đề án", Some(ConvMediaKind::File), 50)
            .unwrap();
        assert_eq!(in_file.len(), 1);
        assert_eq!(in_file[0].msg_id, "2");

        // Global search matches convs + messages with Vietnamese Unicode without flooding hits by conv title
        let (convs, hits) = st.search_global("đỗ minh", GlobalSearchScope::All, 50).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].id, "u1");
        assert!(hits.is_empty());

        let (_, msg_hits) = st.search_global("đại hội", GlobalSearchScope::Messages, 50).unwrap();
        assert_eq!(msg_hits.len(), 1);
        assert_eq!(msg_hits[0].msg.msg_id, "1");

        let (_, link_hits) = st.search_global("", GlobalSearchScope::Links, 50).unwrap();
        assert_eq!(link_hits.len(), 1);
        assert_eq!(link_hits[0].msg.msg_id, "3");

        let (_, media_hits) = st.search_global("", GlobalSearchScope::Media, 50).unwrap();
        assert_eq!(media_hits.len(), 1);
        assert_eq!(media_hits[0].msg.msg_id, "5");
    }

    #[test]
    fn load_messages_around_centers_target_in_large_history() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        let mut batch = Vec::new();
        for i in 1..=200i64 {
            batch.push(ChatMessage {
                msg_id: i.to_string(),
                cli_msg_id: i.to_string(),
                conv_id: "u1".to_string(),
                sender_id: "u1".to_string(),
                sender_name: "U".to_string(),
                content: format!("msg {i}"),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: i * 1000,
                is_self: false,
                msg_type: "webchat".to_string(),
            });
        }
        st.insert_messages_batch(&batch).unwrap();

        let window = st.load_messages_around("u1", "50", 50_000, 10).unwrap();
        assert!(!window.is_empty());
        assert_eq!(window.first().unwrap().msg_id, "41");
        assert_eq!(window.last().unwrap().msg_id, "60");
        assert!(window.iter().any(|m| m.msg_id == "50"));
    }

    #[test]
    fn load_conv_media_separates_photo_video_file_link_location() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        let mk = |mid: &str, mtype: &str, content: &str, file_url: &str, ts: i64| ChatMessage {
            msg_id: mid.to_string(),
            cli_msg_id: mid.to_string(),
            conv_id: "g9".to_string(),
            sender_id: "1".to_string(),
            sender_name: "U".to_string(),
            content: content.to_string(),
            thumb_url: String::new(),
            file_url: file_url.to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: ts,
            is_self: false,
            msg_type: mtype.to_string(),
        };
        st.insert_messages_batch(&[
            mk("1", "chat.photo", "[Hình ảnh]", "https://cdn/1.jpg", 100),
            mk("2", "chat.video.msg", "[Video]", "https://cdn/2.mp4", 200),
            mk("3", "share.file", "[File] spec.zip", "https://cdn/3.zip", 300),
            mk("4", "chat.recommended", "Rust", "https://rust-lang.org", 400),
            mk("5", "chat.location.new", "[Vị trí] Dinh Độc Lập", "https://maps.google.com/?q=10.777,106.695", 500),
            mk("6", "chat.recommended", "Điểm hẹn\n──\nGoogle Maps", "https://maps.google.com/?q=21.028,105.854", 600),
        ])
        .unwrap();

        assert_eq!(st.load_conv_media("g9", ConvMediaKind::PhotoVideo, 50).unwrap().len(), 2);
        assert_eq!(st.load_conv_media("g9", ConvMediaKind::File, 50).unwrap().len(), 1);
        // Message 6 is a Google Maps link card -> classified under Location, NOT generic Link
        let links = st.load_conv_media("g9", ConvMediaKind::Link, 50).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].msg_id, "4");
        let locs = st.load_conv_media("g9", ConvMediaKind::Location, 50).unwrap();
        assert_eq!(locs.len(), 2);
    }

    #[test]
    fn delete_pin_and_unread_mutations_persist_cleanly() {
        let st = Storage::open_in_memory().expect("in-memory sqlite");
        let c = st
            .ensure_direct_conversation("u77", "Minh", "https://avt/u77.jpg")
            .unwrap();
        assert_eq!(c.id, "u77");
        assert!(!c.is_pinned);

        st.set_conversation_pinned("u77", true).unwrap();
        st.set_conversation_manual_unread("u77", true).unwrap();
        let updated = st.get_conversation("u77").unwrap();
        assert!(updated.is_pinned);
        assert_eq!(updated.unread_count, 1);

        st.insert_message(&ChatMessage {
            msg_id: "10".to_string(),
            cli_msg_id: "10".to_string(),
            conv_id: "u77".to_string(),
            sender_id: "u77".to_string(),
            sender_name: "Minh".to_string(),
            content: "Hello".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();
        st.reconcile_conversation_timestamps();
        assert!(st.delete_message_local("u77", "10", "10"));
        assert!(st.get_message("u77", "10").is_none());
        assert_eq!(st.get_conversation("u77").unwrap().last_message, "");
    }

    #[test]
    fn search_supports_vietnamese_diacritic_folding_nfd_quote_and_json() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "1000000000000001001".to_string(),
                peer_id: "1000000000000001001".to_string(),
                name: "Nguyễn Hiển".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 1000,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "g555666777".to_string(),
                peer_id: "555666777".to_string(),
                name: "Kế hoạch Quý 4".to_string(),
                is_group: true,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 900,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        st.insert_messages_batch(&[
            ChatMessage {
                msg_id: "1".to_string(),
                cli_msg_id: "1".to_string(),
                conv_id: "1000000000000001001".to_string(),
                sender_id: "1000000000000001001".to_string(),
                sender_name: "Nguyễn Hiển".to_string(),
                content: "Họp với Hiển lúc 9h".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 1000,
                is_self: false,
                msg_type: "webchat".to_string(),
            },
            ChatMessage {
                msg_id: "2".to_string(),
                cli_msg_id: "2".to_string(),
                conv_id: "1000000000000001001".to_string(),
                sender_id: "self".to_string(),
                sender_name: "Tôi".to_string(),
                content: "Ok nha".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: "Hiển: Nhớ gửi báo cáo".to_string(),
                reactions: String::new(),
                timestamp_ms: 2000,
                is_self: true,
                msg_type: "webchat".to_string(),
            },
            ChatMessage {
                msg_id: "3".to_string(),
                cli_msg_id: "3".to_string(),
                conv_id: "1000000000000001001".to_string(),
                sender_id: "1000000000000001001".to_string(),
                sender_name: "Nguyễn Hiển".to_string(),
                content: "Hie\u{0302}\u{0309}n gửi ảnh NFD".to_string(),
                thumb_url: "https://cdn.example/img.jpg".to_string(),
                file_url: "https://cdn.example/img.jpg".to_string(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 3000,
                is_self: false,
                msg_type: "chat.photo".to_string(),
            },
            ChatMessage {
                msg_id: "4".to_string(),
                cli_msg_id: "4".to_string(),
                conv_id: "1000000000000001001".to_string(),
                sender_id: "1000000000000001001".to_string(),
                sender_name: "Trần Minh".to_string(),
                content: r#"{"title":"Tài liệu hợp đồng","href":"https://files.example/hd.pdf"}"#.to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 4000,
                is_self: false,
                msg_type: "chat.recommended".to_string(),
            },
        ])
        .unwrap();

        // ASCII unaccented "hien" matches NFC "Hiển", quote_preview "Hiển", and NFD "Hie\u{0302}\u{0309}n"
        let ascii_hits = st
            .search_messages_in_conv("1000000000000001001", "hien", None, 50)
            .unwrap();
        assert_eq!(ascii_hits.len(), 3);

        // Exact NFC accented query "hiển" matches both NFC and NFD, and does not falsely match unrelated tone
        let nfc_hits = st
            .search_messages_in_conv("1000000000000001001", "hiển", None, 50)
            .unwrap();
        assert_eq!(nfc_hits.len(), 3);
        assert!(st
            .search_messages_in_conv("1000000000000001001", "hiền", None, 50)
            .unwrap()
            .is_empty());

        // Quote preview search ("bao cao") + JSON content search ("hop dong")
        let quote_hits = st
            .search_messages_in_conv("1000000000000001001", "bao cao", None, 50)
            .unwrap();
        assert_eq!(quote_hits.len(), 1);
        assert_eq!(quote_hits[0].msg_id, "2");

        let json_hits = st
            .search_messages_in_conv("1000000000000001001", "hop dong", None, 50)
            .unwrap();
        assert_eq!(json_hits.len(), 1);
        assert_eq!(json_hits[0].msg_id, "4");

        let sender_hits = st
            .search_messages_in_conv("1000000000000001001", "tran minh", None, 50)
            .unwrap();
        assert_eq!(sender_hits.len(), 1);
        assert_eq!(sender_hits[0].msg_id, "4");

        // Global search matches convs & messages diacritic-insensitively
        let (convs, msg_hits) = st
            .search_global("nguyen hien", GlobalSearchScope::All, 50)
            .unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(msg_hits.len(), 2, "sender_name matches msgs 1 and 3");

        let (title_convs, title_msg_hits) = st
            .search_global("ke hoach quy", GlobalSearchScope::All, 50)
            .unwrap();
        assert_eq!(title_convs.len(), 1);
        assert!(title_msg_hits.is_empty(), "conv title hit only must not invent msg hits");

        let (_, g_msg_hits) = st
            .search_global("bao cao", GlobalSearchScope::Messages, 50)
            .unwrap();
        assert_eq!(g_msg_hits.len(), 1);
        assert_eq!(g_msg_hits[0].msg.msg_id, "2");
    }

    #[test]
    fn startup_repair_merges_u_prefixed_convs_rescues_orphans_and_recovers_media_payloads() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");

        // Seed duplicate conversations: "u1000000000000001" and "1000000000000001"
        st.upsert_conversations(&[
            Conversation {
                id: "1000000000000001".to_string(),
                peer_id: "1000000000000001".to_string(),
                name: "Bạn Đồng Nghiệp".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 0,
                unread_count: 0,
                avatar_url: "https://avt/1.jpg".to_string(),
            },
            Conversation {
                id: "u1000000000000001".to_string(),
                peer_id: "1000000000000001".to_string(),
                name: "1000000000000001".to_string(),
                is_group: false,
                is_pinned: true,
                last_message: "Hi".to_string(),
                last_ts: 1000,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        st.insert_messages_batch(&[
            ChatMessage {
                msg_id: "101".to_string(),
                cli_msg_id: "101".to_string(),
                conv_id: "u1000000000000001".to_string(),
                sender_id: "1000000000000001".to_string(),
                sender_name: String::new(),
                content: "Tin nhắn cũ ở bản u-prefix".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 1000,
                is_self: false,
                msg_type: "webchat".to_string(),
            },
            ChatMessage {
                msg_id: "102".to_string(),
                cli_msg_id: "102".to_string(),
                conv_id: "u1000000000000001".to_string(),
                sender_id: "1000000000000001".to_string(),
                sender_name: String::new(),
                content: r#"{"thumb":"https://cdn/t.jpg","oriUrl":"https://cdn/p.jpg","title":"Ảnh cũ"}"#.to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 2000,
                is_self: false,
                msg_type: "chat.photo".to_string(),
            },
            // Orphan message without a conversation row
            ChatMessage {
                msg_id: "201".to_string(),
                cli_msg_id: "201".to_string(),
                conv_id: "2000000000000002".to_string(),
                sender_id: "2000000000000002".to_string(),
                sender_name: "Người lạ".to_string(),
                content: "Xem https://example.org/doc nhé".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 3000,
                is_self: false,
                msg_type: "chat.webcontent".to_string(),
            },
        ])
        .unwrap();

        let stats = st.repair_and_migrate_db();
        assert_eq!(stats.merged_convs, 1);
        assert_eq!(stats.rescued_orphan_convs, 1);
        assert!(stats.repaired_payloads >= 2);

        // Duplicate removed, merged conversation retains name, pin, and all messages
        assert!(st.get_conversation("u1000000000000001").is_none());
        let merged = st.get_conversation("1000000000000001").unwrap();
        assert_eq!(merged.name, "Bạn Đồng Nghiệp");
        assert!(merged.is_pinned);
        assert_eq!(st.count_messages_for_conv("1000000000000001"), 2);

        // Search & media immediately work after repair
        let hits = st
            .search_messages_in_conv("1000000000000001", "u-prefix", None, 20)
            .unwrap();
        assert_eq!(hits.len(), 1);

        let photos = st
            .load_conv_media("1000000000000001", ConvMediaKind::PhotoVideo, 20)
            .unwrap();
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].thumb_url, "https://cdn/t.jpg");
        assert_eq!(photos[0].file_url, "https://cdn/p.jpg");
        assert_eq!(photos[0].content, "[Hình ảnh] Ảnh cũ");

        // Orphan conversation rescued & webcontent link extracted
        assert!(st.get_conversation("2000000000000002").is_some());
        let links = st
            .load_conv_media("2000000000000002", ConvMediaKind::Link, 20)
            .unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].file_url, "https://example.org/doc");

        // Re-running repair is idempotent
        let stats2 = st.repair_and_migrate_db();
        assert_eq!(stats2.merged_convs, 0);
        assert_eq!(stats2.rescued_orphan_convs, 0);
        assert_eq!(stats2.repaired_payloads, 0);
    }

    #[test]
    fn open_read_only_reads_concurrent_wal_db_and_rejects_writes() {
        let tmp_dir = std::env::temp_dir().join(format!("lvz_ro_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let db_path = tmp_dir.join("zalo_native.db");

        // Must fail on nonexistent DB (never creates file)
        assert!(Storage::open_read_only_at(&db_path).is_err());
        assert!(!db_path.exists());

        // Open RW WAL database and write a KV entry
        let conn = rusqlite::Connection::open(&db_path).expect("open rw sqlite");
        let rw = Storage {
            conn,
            read_only: false,
        };
        rw.init_schema().expect("init schema");
        rw.set_kv("stage1_key", "stage1_val").expect("write kv");

        // Concurrent read-only handle reads committed WAL data and rejects mutations
        let ro = Storage::open_read_only_at(&db_path).expect("open read-only sqlite");
        assert_eq!(ro.get_kv("stage1_key").as_deref(), Some("stage1_val"));
        assert!(
            ro.set_kv("stage1_key", "mutated").is_err(),
            "read-only handle must reject writes"
        );
        drop(ro);
        drop(rw);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn p0_1_profile_sanitization_and_cli_precedence_hardening() {
        use super::resolve_active_profile_from;

        // Vietnamese folding + lowercase canonicalization
        assert_eq!(
            sanitize_profile_name("Công Việc_2"),
            Some("congviec_2".to_string())
        );
        assert_eq!(
            sanitize_profile_name("Đức-Shop"),
            Some("duc-shop".to_string())
        );
        assert_eq!(sanitize_profile_name("WorkAccount"), Some("workaccount".to_string()));

        // Reject leading '-', default, empty, emoji-only, and Windows reserved device names
        assert_eq!(sanitize_profile_name("-leading"), None);
        assert_eq!(sanitize_profile_name("  -acc"), None);
        assert_eq!(sanitize_profile_name("DEFAULT"), None);
        assert_eq!(sanitize_profile_name("🚀🚀"), None);
        for reserved in ["CON", "con", "Prn", "AUX", "NUL", "COM1", "com9", "LPT1", "lpt9"] {
            assert_eq!(
                sanitize_profile_name(reserved),
                None,
                "reserved Windows device name {reserved} must be rejected"
            );
        }

        // Length cap 32 chars
        let long = sanitize_profile_name(&"a".repeat(60)).unwrap();
        assert_eq!(long.len(), 32);

        // Explicit --profile CLI arg must NEVER fall back to LVZ_PROFILE env var
        assert_eq!(
            resolve_active_profile_from(["--profile", "default"], Some("work")),
            None
        );
        assert_eq!(
            resolve_active_profile_from(["--profile=default"], Some("work")),
            None
        );
        assert_eq!(
            resolve_active_profile_from(["--profile", "CON"], Some("work")),
            None
        );
        assert_eq!(
            resolve_active_profile_from(["--profile"], Some("work")),
            None
        );
        assert_eq!(
            resolve_active_profile_from(["--profile", "Shop_1"], Some("work")),
            Some("shop_1".to_string())
        );
        // Without --profile CLI arg, LVZ_PROFILE env var is honored and normalized
        assert_eq!(
            resolve_active_profile_from::<[&str; 0], &str>([], Some("Tài Khoản 2")),
            Some("taikhoan2".to_string())
        );
    }

    #[test]
    fn p0_3_repair_rolls_back_on_insert_failure_without_deleting_messages() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "1000000000000001".to_string(),
                peer_id: "1000000000000001".to_string(),
                name: "Target".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: String::new(),
                last_ts: 0,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "u1000000000000001".to_string(),
                peer_id: "1000000000000001".to_string(),
                name: "u1000000000000001".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: "Important".to_string(),
                last_ts: 1000,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();
        st.insert_message(&ChatMessage {
            msg_id: "5001".to_string(),
            cli_msg_id: "5001".to_string(),
            conv_id: "u1000000000000001".to_string(),
            sender_id: "1000000000000001".to_string(),
            sender_name: "Peer".to_string(),
            content: "Must never be lost".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        // Inject a trigger that aborts INSERT into the canonical destination conv_id
        st.conn
            .execute_batch(
                "CREATE TRIGGER fail_merge_insert
                 BEFORE INSERT ON messages
                 WHEN NEW.conv_id = '1000000000000001'
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated disk full');
                 END;",
            )
            .unwrap();

        let stats = st.repair_and_migrate_db();
        assert_eq!(stats.merged_convs, 0);
        // Original u-prefixed conv and message MUST remain completely intact!
        assert!(st.get_conversation("u1000000000000001").is_some());
        let intact = st
            .get_message("u1000000000000001", "5001")
            .expect("message must survive rolled-back migration");
        assert_eq!(intact.content, "Must never be lost");
        // repair_schema_version must NOT be stamped on failed migration
        assert_eq!(st.get_kv(super::REPAIR_SCHEMA_VERSION_KEY), None);
    }

    #[test]
    fn p0_4_dpapi_zpw_sek_transparent_migration_and_vacuum_wipe() {
        let tmp_dir = std::env::temp_dir().join(format!("lvz_dpapi_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let db_path = tmp_dir.join("zalo_native.db");
        let secret_token = "synthetic-zpw-sek-cookie-v090-secret-marker";
        let secret_msg = "SUPER_SECRET_LOGOUT_MARKER_TEXT_998877";

        {
            let conn = rusqlite::Connection::open(&db_path).expect("open db");
            let mut st = Storage {
                conn,
                read_only: false,
            };
            st.init_schema().unwrap();

            // 1. set_kv("zpw_sek") stores DPAPI-protected "dpapi:<b64>", not plaintext
            st.set_kv("zpw_sek", secret_token).unwrap();
            let raw_stored: String = st
                .conn
                .query_row("SELECT v FROM kv WHERE k = 'zpw_sek'", [], |r| r.get(0))
                .unwrap();
            assert!(
                raw_stored.starts_with("dpapi:"),
                "zpw_sek must be DPAPI encrypted at rest"
            );
            assert!(!raw_stored.contains(secret_token));
            assert_eq!(st.get_kv("zpw_sek").as_deref(), Some(secret_token));

            // 2. Legacy plaintext zpw_sek is accepted on read AND transparently re-encrypted
            st.conn
                .execute(
                    "UPDATE kv SET v = ?1 WHERE k = 'zpw_sek'",
                    rusqlite::params!["legacy-plaintext-cookie-value"],
                )
                .unwrap();
            assert_eq!(
                st.get_kv("zpw_sek").as_deref(),
                Some("legacy-plaintext-cookie-value")
            );
            let migrated_raw: String = st
                .conn
                .query_row("SELECT v FROM kv WHERE k = 'zpw_sek'", [], |r| r.get(0))
                .unwrap();
            assert!(
                migrated_raw.starts_with("dpapi:"),
                "legacy plaintext zpw_sek must be re-encrypted on read"
            );
            assert_eq!(
                st.get_kv("zpw_sek").as_deref(),
                Some("legacy-plaintext-cookie-value")
            );

            // 3. Insert sensitive data then clear_account_data() -> WAL truncated & VACUUMed
            st.insert_message(&ChatMessage {
                msg_id: "9001".to_string(),
                cli_msg_id: "9001".to_string(),
                conv_id: "u1".to_string(),
                sender_id: "u1".to_string(),
                sender_name: "Alice".to_string(),
                content: secret_msg.to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 1000,
                is_self: false,
                msg_type: "webchat".to_string(),
            })
            .unwrap();
            st.clear_account_data().unwrap();
            assert_eq!(st.get_kv("zpw_sek"), None);
        }

        let db_bytes = std::fs::read(&db_path).expect("read db");
        assert!(
            !db_bytes.windows(secret_msg.len()).any(|w| w == secret_msg.as_bytes()),
            "wiped message content must not linger in DB freelist after VACUUM"
        );
        let wal_path = db_path.with_extension("db-wal");
        if wal_path.exists() {
            let wal_bytes = std::fs::read(&wal_path).unwrap_or_default();
            assert!(
                !wal_bytes.windows(secret_msg.len()).any(|w| w == secret_msg.as_bytes()),
                "wiped message content must not linger in -wal after checkpoint(TRUNCATE)"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn p1_2_p1_12_p1_13_repair_dedupes_cli_shadows_recovers_locations_and_cleans_bad_thumbs() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.ensure_direct_conversation("1000000000000001", "Bob", "").unwrap();

        let mk = |mid: &str, cli: &str, mtype: &str, content: &str, thumb: &str, file: &str| ChatMessage {
            msg_id: mid.to_string(),
            cli_msg_id: cli.to_string(),
            conv_id: "1000000000000001".to_string(),
            sender_id: "1000000000000001".to_string(),
            sender_name: String::new(),
            content: content.to_string(),
            thumb_url: thumb.to_string(),
            file_url: file.to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1700000000000,
            is_self: false,
            msg_type: mtype.to_string(),
        };

        // Insert legacy duplicate pair (bypassing new guard via direct SQL to simulate pre-v0.9 DB)
        st.conn
            .execute(
                "INSERT INTO messages(msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type)
                 VALUES ('1700000001234', '1700000001234', '1000000000000001', '1000000000000001', 'BobShadow', 'Hello dup', '', '', '', '❤️', 1700000001234, 0, 'webchat'),
                        ('8563924954941', '1700000001234', '1000000000000001', '1000000000000001', '', 'Hello dup', '', '', '', '', 1700000001500, 0, 'webchat')",
                [],
            )
            .unwrap();

        // Stringified & nested location JSON rows + invalid thumb rows
        st.insert_messages_batch(&[
            mk(
                "loc1",
                "loc1",
                "chat.location.new",
                r#"{"lat":"10.7721","lng":"106.6983","title":"Bến Thành"}"#,
                "",
                "",
            ),
            mk(
                "loc2",
                "loc2",
                "chat.location.new",
                r#"{"params":{"location":{"latitude":"21.0285","longitude":"105.8542"}},"title":"Hồ Gươm"}"#,
                "",
                "",
            ),
            mk(
                "bad_dlfl",
                "bad_dlfl",
                "share.file",
                "[File] report.pdf",
                "https://file-stal-14.dlfl.vn/gr/abc",
                "https://file-stal-14.dlfl.vn/gr/abc",
            ),
            mk(
                "bad_mp4",
                "bad_mp4",
                "chat.video.msg",
                "[Video]",
                "https://cdn.example/clip.mp4",
                "https://cdn.example/clip.mp4",
            ),
            mk(
                "bad_web",
                "bad_web",
                "chat.recommended",
                "Post",
                "https://x.com/user/status/12345",
                "https://x.com/user/status/12345",
            ),
            mk(
                "bad_local",
                "bad_local",
                "chat.photo",
                "[Hình ảnh]",
                "local://photo/bad_local",
                "local://photo/bad_local",
            ),
            mk(
                "good_thumb",
                "good_thumb",
                "chat.recommended",
                "Rust",
                "https://doc.rust-lang.org/thumb.png",
                "https://doc.rust-lang.org",
            ),
        ])
        .unwrap();

        let stats = st.repair_and_migrate_db();
        assert_eq!(stats.deduped_msgs, 1);
        assert!(stats.repaired_payloads >= 2);
        assert!(stats.cleaned_bad_thumbs >= 4);
        assert_eq!(st.get_kv(super::REPAIR_SCHEMA_VERSION_KEY).as_deref(), Some("2"));

        // Duplicate shadow removed, server row preserved with merged sender_name & reactions
        let server_msg = st.get_message("1000000000000001", "8563924954941").unwrap();
        assert_eq!(server_msg.sender_name, "BobShadow");
        assert_eq!(server_msg.reactions, "❤️");
        let count_cli: i64 = st
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = '1000000000000001' AND cli_msg_id = '1700000001234'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_cli, 1);

        // Both stringified/nested locations recovered
        let loc1 = st.get_message("1000000000000001", "loc1").unwrap();
        assert_eq!(loc1.file_url, "https://maps.google.com/?q=10.772100,106.698300");
        assert_eq!(loc1.content, "[Vị trí] Bến Thành");
        let loc2 = st.get_message("1000000000000001", "loc2").unwrap();
        assert_eq!(loc2.file_url, "https://maps.google.com/?q=21.028500,105.854200");
        assert_eq!(loc2.content, "[Vị trí] Hồ Gươm");

        // Invalid thumbs cleared, valid thumb kept
        assert_eq!(st.get_message("1000000000000001", "bad_dlfl").unwrap().thumb_url, "");
        assert_eq!(st.get_message("1000000000000001", "bad_mp4").unwrap().thumb_url, "");
        assert_eq!(st.get_message("1000000000000001", "bad_web").unwrap().thumb_url, "");
        let local_cleaned = st.get_message("1000000000000001", "bad_local").unwrap();
        assert_eq!(local_cleaned.thumb_url, "");
        assert_eq!(local_cleaned.file_url, "");
        assert_eq!(
            st.get_message("1000000000000001", "good_thumb").unwrap().thumb_url,
            "https://doc.rust-lang.org/thumb.png"
        );

        // Live insert_message / insert_messages_batch dedupe in both orders
        st.insert_message(&mk("1700000099999", "1700000099999", "webchat", "shadow", "", ""))
            .unwrap();
        st.insert_message(&mk("9563924954999", "1700000099999", "webchat", "server", "", ""))
            .unwrap();
        // Reverse order: shadow arriving after server row must be skipped
        st.insert_message(&mk("1700000099999", "1700000099999", "webchat", "late shadow", "", ""))
            .unwrap();
        let count_live: i64 = st
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = '1000000000000001' AND cli_msg_id = '1700000099999'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count_live, 1);
    }

    #[test]
    fn p1_14_p1_15_link_filter_on_conflict_and_profile_name_guards() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");

        // P1-14: Empty-URL chat.recommended must NOT match ConvMediaKind::Link
        st.insert_messages_batch(&[
            ChatMessage {
                msg_id: "r1".to_string(),
                cli_msg_id: "r1".to_string(),
                conv_id: "1000000000000001".to_string(),
                sender_id: "1000000000000001".to_string(),
                sender_name: "Alice".to_string(),
                content: "Liên kết chia sẻ không có URL".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 1000,
                is_self: false,
                msg_type: "chat.recommended".to_string(),
            },
            ChatMessage {
                msg_id: "r2".to_string(),
                cli_msg_id: "r2".to_string(),
                conv_id: "1000000000000001".to_string(),
                sender_id: "1000000000000001".to_string(),
                sender_name: "Alice".to_string(),
                content: "Zalo Docs".to_string(),
                thumb_url: String::new(),
                file_url: "https://example.org/docs".to_string(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 2000,
                is_self: false,
                msg_type: "chat.recommended".to_string(),
            },
        ])
        .unwrap();
        let links = st
            .load_conv_media("1000000000000001", ConvMediaKind::Link, 50)
            .unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].msg_id, "r2");

        // P1-15 (a): ON CONFLICT clears thumb_url, file_url, quote_preview on chat.undo/chat.delete
        let photo = ChatMessage {
            msg_id: "p1".to_string(),
            cli_msg_id: "p1".to_string(),
            conv_id: "1000000000000001".to_string(),
            sender_id: "1000000000000001".to_string(),
            sender_name: "Alice".to_string(),
            content: "[Hình ảnh] Secret".to_string(),
            thumb_url: "https://cdn.example/t.jpg".to_string(),
            file_url: "https://cdn.example/f.jpg".to_string(),
            quote_preview: "Bob: hi".to_string(),
            reactions: "❤️".to_string(),
            timestamp_ms: 3000,
            is_self: false,
            msg_type: "chat.photo".to_string(),
        };
        st.insert_message(&photo).unwrap();
        st.insert_message(&ChatMessage {
            content: "[Tin nhắn đã thu hồi]".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            msg_type: "chat.undo".to_string(),
            ..photo.clone()
        })
        .unwrap();
        let undone = st.get_message("1000000000000001", "p1").unwrap();
        assert_eq!(undone.msg_type, "chat.undo");
        assert_eq!(undone.thumb_url, "");
        assert_eq!(undone.file_url, "");
        assert_eq!(undone.quote_preview, "");
        assert_eq!(undone.reactions, "");

        // P1-15 (b): webchat upgrades to media type; raw JSON never clobbers clean text
        let base = ChatMessage {
            msg_id: "up1".to_string(),
            cli_msg_id: "up1".to_string(),
            conv_id: "1000000000000001".to_string(),
            sender_id: "1000000000000001".to_string(),
            sender_name: "Alice".to_string(),
            content: "[Hình ảnh] Clean".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 4000,
            is_self: false,
            msg_type: "webchat".to_string(),
        };
        st.insert_message(&base).unwrap();
        st.insert_message(&ChatMessage {
            content: r#"{"title":"Raw json payload that is much longer than clean text"}"#.to_string(),
            thumb_url: "https://cdn.example/t2.jpg".to_string(),
            msg_type: "chat.photo".to_string(),
            ..base.clone()
        })
        .unwrap();
        let upgraded = st.get_message("1000000000000001", "up1").unwrap();
        assert_eq!(upgraded.msg_type, "chat.photo");
        assert_eq!(upgraded.content, "[Hình ảnh] Clean");
        assert_eq!(upgraded.thumb_url, "https://cdn.example/t2.jpg");

        // P1-15 (c): update_conversation_profile & ensure_direct_conversation never overwrite real name with numeric UID
        st.ensure_direct_conversation("1000000000000001", "Nguyễn Văn A", "https://avt/a.jpg")
            .unwrap();
        st.ensure_direct_conversation("1000000000000001", "", "").unwrap();
        st.update_conversation_profile("1000000000000001", "1000000000000001", false, "1000000000000001", "")
            .unwrap();
        st.update_conversation_profile("1000000000000001", "1000000000000001", false, "999888777", "")
            .unwrap();
        assert_eq!(
            st.get_conversation("1000000000000001").unwrap().name,
            "Nguyễn Văn A"
        );

        // P2-9: update_conversation_preview never clobbers preview with empty last_message
        st.update_conversation_preview("1000000000000001", "1000000000000001", "", false, "Xin chào", 5000, 0)
            .unwrap();
        st.update_conversation_preview("1000000000000001", "1000000000000001", "", false, "", 6000, 0)
            .unwrap();
        let conv = st.get_conversation("1000000000000001").unwrap();
        assert_eq!(conv.last_message, "Xin chào");
        assert_eq!(conv.last_ts, 6000);
    }

    #[test]
    fn p1_16_p2_9_indexes_wal_checkpoint_and_readonly_mutation_returns_none() {
        let tmp_dir = std::env::temp_dir().join(format!("lvz_wal_ckpt_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        let db_path = tmp_dir.join("zalo_native.db");

        {
            let conn = rusqlite::Connection::open(&db_path).expect("open rw");
            let rw = Storage {
                conn,
                read_only: false,
            };
            rw.init_schema().unwrap();

            // Verify required indexes exist
            for idx in [
                "idx_messages_conv_ts",
                "idx_messages_conv_cli",
                "idx_messages_local_cli",
            ] {
                let exists: bool = rw
                    .conn
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1",
                        rusqlite::params![idx],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                assert!(exists, "expected index {idx} in sqlite_master");
            }

            rw.insert_message(&ChatMessage {
                msg_id: "m1".to_string(),
                cli_msg_id: "c1".to_string(),
                conv_id: "u1".to_string(),
                sender_id: "u1".to_string(),
                sender_name: "Alice".to_string(),
                content: "hello".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 1000,
                is_self: false,
                msg_type: "webchat".to_string(),
            })
            .unwrap();
            rw.checkpoint_wal();

            // Read-only handle must return None when UPDATE fails in mutation helpers
            let ro = Storage::open_read_only_at(&db_path).expect("open ro");
            assert!(ro.mark_message_undone("u1", "m1").is_none());
            assert!(ro.mark_message_deleted("u1", "m1").is_none());
            assert!(ro.append_message_reaction("u1", "m1", "👍").is_none());
            // Drop of ro skips checkpoint_wal cleanly; drop of rw runs checkpoint_wal
        }

        let wal_path = db_path.with_extension("db-wal");
        if wal_path.exists() {
            assert_eq!(
                std::fs::metadata(&wal_path).unwrap().len(),
                0,
                "WAL must be truncated on Storage::drop"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn insert_message_preserves_shadow_metadata_atomically_and_guards_jxl_conflict() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");

        // 1. Optimistic local-% row carries local metadata (reactions, thumb, quote, timestamp).
        let local = ChatMessage {
            msg_id: "local-1700001".to_string(),
            cli_msg_id: "1700001".to_string(),
            conv_id: "u10".to_string(),
            sender_id: "self".to_string(),
            sender_name: "Me".to_string(),
            content: "[Hình ảnh] caption".to_string(),
            thumb_url: "https://cdn.zdn.vn/gr/jpg/t1.jpg".to_string(),
            file_url: "https://cdn.zdn.vn/gr/jpg/hd1.jpg".to_string(),
            quote_preview: "Bob: original".to_string(),
            reactions: "👍".to_string(),
            timestamp_ms: 555_000,
            is_self: true,
            msg_type: "chat.photo".to_string(),
        };
        st.insert_message(&local).unwrap();

        // Server echo arrives via insert_message omitting reactions/quote_preview/thumb/file.
        let server_echo = ChatMessage {
            msg_id: "9000001".to_string(),
            cli_msg_id: "1700001".to_string(),
            conv_id: "u10".to_string(),
            sender_id: "self".to_string(),
            sender_name: String::new(),
            content: String::new(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 555_999,
            is_self: true,
            msg_type: "webchat".to_string(),
        };
        st.insert_message(&server_echo).unwrap();
        assert!(st.get_message("u10", "local-1700001").is_none());
        let saved = st.get_message("u10", "9000001").expect("merged row must exist");
        assert_eq!(saved.reactions, "👍");
        assert_eq!(saved.thumb_url, "https://cdn.zdn.vn/gr/jpg/t1.jpg");
        assert_eq!(saved.file_url, "https://cdn.zdn.vn/gr/jpg/hd1.jpg");
        assert_eq!(saved.quote_preview, "Bob: original");
        assert_eq!(saved.timestamp_ms, 555_000);
        assert_eq!(saved.msg_type, "chat.photo");
        assert_eq!(saved.content, "[Hình ảnh] caption");

        // 2. Shadow row (msg_id == cli_msg_id) deleted during insert_messages_batch also preserves metadata.
        let shadow = ChatMessage {
            msg_id: "2700002".to_string(),
            cli_msg_id: "2700002".to_string(),
            conv_id: "u10".to_string(),
            sender_id: "self".to_string(),
            sender_name: "Me".to_string(),
            content: "[Hình ảnh] shadow".to_string(),
            thumb_url: "https://cdn.zdn.vn/no/jpg/s2.jpg".to_string(),
            file_url: "https://cdn.zdn.vn/no/jpg/hd2.jpg".to_string(),
            quote_preview: "Alice: ref".to_string(),
            reactions: "❤️".to_string(),
            timestamp_ms: 666_000,
            is_self: true,
            msg_type: "chat.photo".to_string(),
        };
        st.insert_message(&shadow).unwrap();
        let batch_echo = ChatMessage {
            msg_id: "9000002".to_string(),
            cli_msg_id: "2700002".to_string(),
            conv_id: "u10".to_string(),
            sender_id: "self".to_string(),
            sender_name: String::new(),
            content: r#"{"thumb":"x"}"#.to_string(),
            thumb_url: "https://cdn.zdn.vn/no/jxl/s2".to_string(),
            file_url: "https://cdn.zdn.vn/no/jxl/s2".to_string(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 666_500,
            is_self: true,
            msg_type: "chat.photo".to_string(),
        };
        st.insert_messages_batch(&[batch_echo]).unwrap();
        let shadow_count: i64 = st
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = 'u10' AND msg_id = '2700002'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(shadow_count, 0, "shadow row must be deleted by batch echo");
        let saved2 = st.get_message("u10", "9000002").unwrap();
        assert_eq!(saved2.reactions, "❤️");
        assert_eq!(saved2.thumb_url, "https://cdn.zdn.vn/no/jpg/s2.jpg");
        assert_eq!(saved2.file_url, "https://cdn.zdn.vn/no/jpg/hd2.jpg");
        assert_eq!(saved2.quote_preview, "Alice: ref");
        assert_eq!(saved2.timestamp_ms, 666_000);

        // 3. ON CONFLICT guard: .jxl / /jxl/ cannot overwrite non-JXL thumb_url, and
        //    excluded.file_url == excluded.thumb_url cannot clobber a distinct existing file_url.
        st.insert_message(&ChatMessage {
            thumb_url: "https://cdn.zdn.vn/gr/jxl/new.jxl".to_string(),
            file_url: "https://cdn.zdn.vn/gr/jxl/new.jxl".to_string(),
            ..saved.clone()
        })
        .unwrap();
        let after_jxl_conflict = st.get_message("u10", "9000001").unwrap();
        assert_eq!(after_jxl_conflict.thumb_url, "https://cdn.zdn.vn/gr/jpg/t1.jpg");
        assert_eq!(after_jxl_conflict.file_url, "https://cdn.zdn.vn/gr/jpg/hd1.jpg");

        // Extensionless /jxl/ also blocked from overwriting non-JXL thumb; distinct non-JXL hdUrl still upgrades.
        st.insert_message(&ChatMessage {
            thumb_url: "https://cdn.zdn.vn/no/jxl/tok123".to_string(),
            file_url: "https://cdn.zdn.vn/no/jpg/real_hd.jpg".to_string(),
            ..saved.clone()
        })
        .unwrap();
        let after_hd_upgrade = st.get_message("u10", "9000001").unwrap();
        assert_eq!(after_hd_upgrade.thumb_url, "https://cdn.zdn.vn/gr/jpg/t1.jpg");
        assert_eq!(after_hd_upgrade.file_url, "https://cdn.zdn.vn/no/jpg/real_hd.jpg");
    }

    #[test]
    fn reconcile_by_id_and_media_queries_filter_empty_urls_and_push_sql_predicates() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "c1".to_string(),
                peer_id: "c1".to_string(),
                name: "Conv 1".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: "old".to_string(),
                last_ts: 10,
                unread_count: 0,
                avatar_url: String::new(),
            },
            Conversation {
                id: "c2".to_string(),
                peer_id: "c2".to_string(),
                name: "Conv 2".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: "server preview c2".to_string(),
                last_ts: 999,
                unread_count: 0,
                avatar_url: String::new(),
            },
        ])
        .unwrap();

        st.insert_messages_batch(&[
            ChatMessage {
                msg_id: "1".to_string(),
                cli_msg_id: "1".to_string(),
                conv_id: "c1".to_string(),
                sender_id: "c1".to_string(),
                sender_name: "A".to_string(),
                content: "Newest c1".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 5000,
                is_self: false,
                msg_type: "webchat".to_string(),
            },
            // Empty-URL photo row must be excluded from PhotoVideo galleries & search_global(Media).
            ChatMessage {
                msg_id: "2".to_string(),
                cli_msg_id: "2".to_string(),
                conv_id: "c1".to_string(),
                sender_id: "c1".to_string(),
                sender_name: "A".to_string(),
                content: "[Hình ảnh] dead".to_string(),
                thumb_url: String::new(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 6000,
                is_self: false,
                msg_type: "chat.photo".to_string(),
            },
            // Valid photo with lowercase/variant msgType.
            ChatMessage {
                msg_id: "3".to_string(),
                cli_msg_id: "3".to_string(),
                conv_id: "c1".to_string(),
                sender_id: "c1".to_string(),
                sender_name: "A".to_string(),
                content: "[Hình ảnh] live".to_string(),
                thumb_url: "https://cdn.example/live.jpg".to_string(),
                file_url: String::new(),
                quote_preview: String::new(),
                reactions: String::new(),
                timestamp_ms: 7000,
                is_self: false,
                msg_type: "chat.photo.hd".to_string(),
            },
        ])
        .unwrap();

        st.reconcile_conversation_by_id("c1");
        st.reconcile_conversation_by_id("c2");
        let c1 = st.get_conversation("c1").unwrap();
        assert_eq!(c1.last_ts, 7000);
        assert_eq!(c1.last_message, "[Hình ảnh] live");
        // Empty c2 keeps its server preview when reconciled via reconcile_conversation_by_id.
        let c2 = st.get_conversation("c2").unwrap();
        assert_eq!(c2.last_ts, 999);
        assert_eq!(c2.last_message, "server preview c2");

        let media = st.load_conv_media("c1", ConvMediaKind::PhotoVideo, 20).unwrap();
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].msg_id, "3");

        let (_, global_media) = st.search_global("", GlobalSearchScope::Media, 20).unwrap();
        assert_eq!(global_media.len(), 1);
        assert_eq!(global_media[0].msg.msg_id, "3");

        let in_conv_photos = st
            .search_messages_in_conv("c1", "live", Some(ConvMediaKind::PhotoVideo), 20)
            .unwrap();
        assert_eq!(in_conv_photos.len(), 1);
        assert_eq!(in_conv_photos[0].msg_id, "3");

        // Location SQL prefilter must NOT match non-map photo rows with file_url != ''.
        let locs = st.load_conv_media("c1", ConvMediaKind::Location, 20).unwrap();
        assert!(locs.is_empty());
    }

    #[test]
    fn pinned_messages_replace_load_and_clear_account_data() {
        let mut st = Storage::open_in_memory().unwrap();
        st.insert_message(&ChatMessage {
            msg_id: "9001".to_string(),
            cli_msg_id: "cli_9001".to_string(),
            conv_id: "1000001".to_string(),
            sender_id: "1000001".to_string(),
            sender_name: "An".to_string(),
            content: "Họp 9h sáng mai".to_string(),
            thumb_url: String::new(),
            file_url: String::new(),
            quote_preview: String::new(),
            reactions: String::new(),
            timestamp_ms: 1_700_000_900_000,
            is_self: false,
            msg_type: "webchat".to_string(),
        })
        .unwrap();

        let item = PinnedMessage {
            topic_id: "topic_9001".to_string(),
            topic_type: 2,
            conv_id: "1000001".to_string(),
            msg_id: "9001".to_string(),
            cli_msg_id: "cli_9001".to_string(),
            sender_id: "1000001".to_string(),
            sender_name: "An".to_string(),
            preview: "Họp 9h sáng mai".to_string(),
            thumb_url: String::new(),
            href: String::new(),
            create_time_ms: 1_700_001_000_000,
            msg_timestamp_ms: 1_700_000_900_000,
            board_version: 42,
        };
        st.replace_pinned_messages("u1000001", std::slice::from_ref(&item), 42)
            .unwrap();

        let (loaded, ver) = st.load_pinned_messages("1000001").unwrap();
        assert_eq!(loaded, vec![item]);
        assert_eq!(ver, 42);
        assert_eq!(
            st.find_message_by_id_or_cli("u1000001", "", "cli_9001")
                .map(|m| m.msg_id),
            Some("9001".to_string())
        );

        let window = st.load_messages_around("1000001", "cli_9001", 0, 10).unwrap();
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].msg_id, "9001");

        st.clear_account_data().unwrap();
        let (after_clear, ver_after) = st.load_pinned_messages("1000001").unwrap();
        assert!(after_clear.is_empty());
        assert_eq!(ver_after, 0);
    }
}
