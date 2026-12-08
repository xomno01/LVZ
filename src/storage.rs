//! Minimal SQLite local cache (`data/zalo_native.db`) with safe non-destructive schema migrations.

use crate::models::{ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope, SearchHit};
use rusqlite::{params, Connection};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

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
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    if clean.is_empty() || clean.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(clean)
    }
}

pub struct Storage {
    conn: Connection,
}

impl Storage {
    pub fn active_profile() -> Option<String> {
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--profile" {
                if let Some(val) = args.next() {
                    if let Some(p) = sanitize_profile_name(&val) {
                        return Some(p);
                    }
                }
            } else if let Some(val) = arg.strip_prefix("--profile=") {
                if let Some(p) = sanitize_profile_name(val) {
                    return Some(p);
                }
            }
        }
        std::env::var("LVZ_PROFILE")
            .ok()
            .and_then(|v| sanitize_profile_name(&v))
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

    pub fn open_default() -> Result<Self, String> {
        let data_dir = Self::data_dir();
        std::fs::create_dir_all(&data_dir).map_err(|e| format!("create data dir: {e}"))?;
        let db_path = data_dir.join("zalo_native.db");
        let conn = Connection::open(&db_path).map_err(|e| format!("open sqlite: {e}"))?;
        let s = Self { conn };
        s.init_schema()?;
        s.backfill_missing_sender_names();
        s.reconcile_conversation_timestamps();
        s.prune_ghost_conversations();
        Ok(s)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(|e| format!("open memory sqlite: {e}"))?;
        let s = Self { conn };
        s.init_schema()?;
        Ok(s)
    }

    fn init_schema(&self) -> Result<(), String> {
        self.conn
            .execute_batch(
                "
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;
                PRAGMA busy_timeout = 5000;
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
                ",
            )
            .map_err(|e| format!("init schema: {e}"))?;

        let _ = self.conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_msg_conv_type_ts ON messages(conv_id, msg_type, timestamp_ms)",
            [],
        );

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
        Ok(())
    }

    pub fn get_kv(&self, key: &str) -> Option<String> {
        self.conn
            .query_row("SELECT v FROM kv WHERE k = ?1", params![key], |row| row.get(0))
            .ok()
    }

    pub fn set_kv(&self, key: &str, val: &str) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO kv(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![key, val],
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
             DELETE FROM kv WHERE k IN ('zpw_sek', 'uid', 'display_name', 'self_avatar_url', 'send2me_id') OR k LIKE 'ws_last_%' OR k LIKE 'ws_pre_%';",
        )
        .map_err(|e| format!("clear_account_data: {e}"))?;
        tx.commit().map_err(|e| format!("commit clear_acct: {e}"))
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
                            WHEN (conversations.name = '' OR conversations.name = conversations.id OR conversations.name = conversations.peer_id)
                                 AND excluded.name != ''
                            THEN excluded.name
                            WHEN excluded.name != '' AND excluded.name != excluded.id AND excluded.name != excluded.peer_id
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
                let _ = stmt.execute(params![id]);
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
            );
            ",
        );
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
                    let _ = stmt.execute(params![id]);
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
                "UPDATE conversations SET unread_count = ?2 WHERE id = ?1",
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
                    let _ = upd_stmt.execute(params![conv_id, final_unread]);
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
                        WHEN (conversations.name = '' OR conversations.name = conversations.id OR conversations.name = conversations.peer_id)
                             AND excluded.name != ''
                        THEN excluded.name
                        ELSE conversations.name
                    END,
                    last_message = CASE
                        WHEN excluded.last_ts >= conversations.last_ts THEN excluded.last_message
                        WHEN conversations.last_message = '' THEN excluded.last_message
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
                    name = CASE WHEN excluded.name != '' THEN excluded.name ELSE conversations.name END,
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
    sender_name = CASE WHEN excluded.sender_name != '' THEN excluded.sender_name ELSE messages.sender_name END,
    thumb_url = CASE
        WHEN INSTR(messages.thumb_url, '#frames=') > 0 AND INSTR(excluded.thumb_url, '#frames=') = 0 THEN messages.thumb_url
        WHEN excluded.thumb_url != '' THEN excluded.thumb_url
        ELSE messages.thumb_url
    END,
    file_url = CASE WHEN excluded.file_url != '' THEN excluded.file_url ELSE messages.file_url END,
    quote_preview = CASE WHEN excluded.quote_preview != '' THEN excluded.quote_preview ELSE messages.quote_preview END,
    content = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.content
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.content
        WHEN messages.content = '' THEN excluded.content
        WHEN LENGTH(excluded.content) > LENGTH(messages.content) THEN excluded.content
        ELSE messages.content
    END,
    msg_type = CASE
        WHEN excluded.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN excluded.msg_type
        WHEN messages.msg_type IN ('chat.undo', 'chat.delete', 'chat.delete.everyone') THEN messages.msg_type
        ELSE messages.msg_type
    END";

impl Storage {
    pub fn insert_message(&self, m: &ChatMessage) -> Result<(), String> {
        if m.conv_id.trim().is_empty() || m.msg_id.trim().is_empty() {
            return Ok(());
        }
        if !m.msg_id.starts_with("local-") && !m.cli_msg_id.trim().is_empty() {
            let _ = self.conn.execute(
                "DELETE FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2",
                params![m.conv_id, m.cli_msg_id.trim()],
            );
        }
        self.conn
            .execute(
                INSERT_MESSAGE_SQL,
                params![
                    m.msg_id,
                    m.cli_msg_id,
                    m.conv_id,
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.thumb_url,
                    m.file_url,
                    m.quote_preview,
                    m.reactions,
                    m.timestamp_ms,
                    if m.is_self { 1 } else { 0 },
                    m.msg_type
                ],
            )
            .map_err(|e| format!("insert_msg: {e}"))?;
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
            let mut del_local_stmt = tx
                .prepare("DELETE FROM messages WHERE conv_id = ?1 AND msg_id LIKE 'local-%' AND cli_msg_id = ?2")
                .map_err(|e| format!("prep del_local_msg: {e}"))?;
            let mut stmt = tx
                .prepare(INSERT_MESSAGE_SQL)
                .map_err(|e| format!("prep batch_msg: {e}"))?;
            for m in msgs {
                if m.conv_id.trim().is_empty() || m.msg_id.trim().is_empty() {
                    continue;
                }
                let cli_trim = m.cli_msg_id.trim();
                if !pending_locals.is_empty()
                    && !m.msg_id.starts_with("local-")
                    && !cli_trim.is_empty()
                    && pending_locals.remove(&(m.conv_id.clone(), cli_trim.to_string()))
                {
                    let _ = del_local_stmt.execute(params![m.conv_id, cli_trim]);
                }
                stmt.execute(params![
                    m.msg_id,
                    m.cli_msg_id,
                    m.conv_id,
                    m.sender_id,
                    m.sender_name,
                    m.content,
                    m.thumb_url,
                    m.file_url,
                    m.quote_preview,
                    m.reactions,
                    m.timestamp_ms,
                    if m.is_self { 1 } else { 0 },
                    m.msg_type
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
        self.conn
            .query_row(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages WHERE conv_id = ?1 AND (msg_id = ?2 OR (cli_msg_id != '' AND cli_msg_id = ?2)) LIMIT 1",
                params![cid, mid],
                |r| {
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
                },
            )
            .ok()
    }

    pub fn mark_message_undone(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let _ = self.conn.execute(
            "UPDATE messages SET content = '[Tin nhắn đã thu hồi]', thumb_url = '', file_url = '', msg_type = 'chat.undo'
             WHERE conv_id = ?1 AND (msg_id = ?2 OR (cli_msg_id != '' AND cli_msg_id = ?2))",
            params![cid, mid],
        );
        self.get_message(cid, mid)
    }

    pub fn mark_message_deleted(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let _ = self.conn.execute(
            "UPDATE messages SET content = '[Tin nhắn đã xóa]', thumb_url = '', file_url = '', msg_type = 'chat.delete'
             WHERE conv_id = ?1 AND (msg_id = ?2 OR (cli_msg_id != '' AND cli_msg_id = ?2))",
            params![cid, mid],
        );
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
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE conv_id = ?1",
                params![conv_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize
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
        if let Some(mut msg) = self.get_message(cid, mid) {
            if !msg.reactions.split_whitespace().any(|t| t == emoji) {
                if msg.reactions.is_empty() {
                    msg.reactions = emoji.to_string();
                } else {
                    msg.reactions = format!("{} {}", msg.reactions, emoji);
                }
                let _ = self.conn.execute(
                    "UPDATE messages SET reactions = ?3 WHERE conv_id = ?1 AND msg_id = ?2",
                    params![cid, msg.msg_id, msg.reactions],
                );
            }
            return Some(msg);
        }
        None
    }

    pub fn clear_message_reactions(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let msg = self.get_message(cid, mid)?;
        let _ = self.conn.execute(
            "UPDATE messages SET reactions = '' WHERE conv_id = ?1 AND msg_id = ?2",
            params![cid, msg.msg_id],
        );
        self.get_message(cid, &msg.msg_id)
    }

    pub fn update_message_thumb(&self, conv_id: &str, msg_id: &str, thumb_url: &str) -> Option<ChatMessage> {
        let cid = conv_id.trim();
        let mid = msg_id.trim();
        if cid.is_empty() || mid.is_empty() {
            return None;
        }
        let _ = self.conn.execute(
            "UPDATE messages SET thumb_url = ?3 WHERE conv_id = ?1 AND (msg_id = ?2 OR (cli_msg_id != '' AND cli_msg_id = ?2))",
            params![cid, mid, thumb_url],
        );
        self.get_message(cid, mid)
    }

    pub fn load_messages(&self, conv_id: &str, limit: usize) -> Result<Vec<ChatMessage>, String> {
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
            .query_map(params![conv_id, limit as i64], read_chat_message_row)
            .map_err(|e| format!("query msg: {e}"))?;
        let mut out = Vec::new();
        for m in rows.flatten() {
            out.push(m);
        }
        out.reverse();
        Ok(out)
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
        let u = uid.trim();
        if u.is_empty() {
            return Err("UID trống".to_string());
        }
        let clean_name = if name.trim().is_empty() { u } else { name.trim() };
        self.update_conversation_profile(u, u, false, clean_name, avatar_url.trim())?;
        self.get_conversation(u)
            .ok_or_else(|| "Không tạo được hội thoại".to_string())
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
            self.reconcile_conversation_timestamps();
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
        let q = query.trim().to_lowercase();
        let cap = limit.max(1);
        let mut stmt = self
            .conn
            .prepare(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages
                 WHERE conv_id = ?1
                 ORDER BY timestamp_ms DESC,
                          CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                          msg_id DESC",
            )
            .map_err(|e| format!("prep search_in_conv: {e}"))?;
        let mut rows = stmt
            .query(params![conv_id.trim()])
            .map_err(|e| format!("query search_in_conv: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step search_in_conv: {e}"))? {
            let Ok(m) = read_chat_message_row(row) else {
                continue;
            };
            if let Some(kind) = media_filter {
                if !msg_matches_media_kind(&m, kind) {
                    continue;
                }
            }
            if !q.is_empty() {
                let matched = m.content.to_lowercase().contains(&q)
                    || m.sender_name.to_lowercase().contains(&q)
                    || m.file_url.to_lowercase().contains(&q);
                if !matched {
                    continue;
                }
            }
            out.push(m);
            if out.len() >= cap {
                break;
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
        let q = query.trim().to_lowercase();
        let cap = limit.max(1);
        let mut matched_convs = Vec::new();

        if matches!(scope, GlobalSearchScope::All | GlobalSearchScope::Conversations) && !q.is_empty()
        {
            for conv in self.load_conversations()? {
                if conv.name.to_lowercase().contains(&q) || conv.peer_id.to_lowercase().contains(&q) {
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
        if q.is_empty()
            && !matches!(
                scope,
                GlobalSearchScope::Media | GlobalSearchScope::Files | GlobalSearchScope::Links
            )
        {
            return Ok((matched_convs, Vec::new()));
        }

        let mut stmt = self
            .conn
            .prepare(
                "SELECT m.msg_id, m.cli_msg_id, m.conv_id, m.sender_id, m.sender_name, m.content,
                        m.thumb_url, m.file_url, m.quote_preview, m.reactions, m.timestamp_ms, m.is_self, m.msg_type,
                        COALESCE(NULLIF(c.name, ''), m.conv_id) AS conv_name,
                        COALESCE(c.is_group, 0) AS is_group
                 FROM messages m
                 LEFT JOIN conversations c ON c.id = m.conv_id
                 ORDER BY m.timestamp_ms DESC,
                          CASE WHEN m.msg_id != '' AND m.msg_id NOT GLOB '*[^0-9]*' THEN CAST(m.msg_id AS INTEGER) ELSE 0 END DESC,
                          m.msg_id DESC",
            )
            .map_err(|e| format!("prep search_global: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("query search_global: {e}"))?;
        let mut hits = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step search_global: {e}"))? {
            let Ok(msg) = read_chat_message_row(row) else {
                continue;
            };
            match scope {
                GlobalSearchScope::Media => {
                    if !msg_matches_media_kind(&msg, ConvMediaKind::PhotoVideo) {
                        continue;
                    }
                }
                GlobalSearchScope::Files => {
                    if !msg_matches_media_kind(&msg, ConvMediaKind::File) {
                        continue;
                    }
                }
                GlobalSearchScope::Links => {
                    if !msg_matches_media_kind(&msg, ConvMediaKind::Link) {
                        continue;
                    }
                }
                GlobalSearchScope::Messages | GlobalSearchScope::All => {}
                GlobalSearchScope::Conversations => break,
            }
            let conv_name: String = row.get(13).unwrap_or_else(|_| msg.conv_id.clone());
            let is_group = row.get::<_, i32>(14).unwrap_or(0) != 0;
            if !q.is_empty() {
                let matched = msg.content.to_lowercase().contains(&q)
                    || msg.sender_name.to_lowercase().contains(&q)
                    || msg.file_url.to_lowercase().contains(&q);
                if !matched {
                    continue;
                }
            }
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
        let cid = conv_id.trim();
        let half = half_window.max(1) as i64;
        let resolved_ts = if target_ts > 0 {
            target_ts
        } else {
            self.get_message(cid, target_msg_id)
                .map(|m| m.timestamp_ms)
                .unwrap_or(0)
        };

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
        let mut combined = Vec::new();
        let mut seen = HashSet::new();

        for m in before_stmt
            .query_map(params![cid, resolved_ts, half], read_chat_message_row)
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
            .query_map(params![cid, resolved_ts, half], read_chat_message_row)
            .map_err(|e| format!("query load_around_after: {e}"))?
            .flatten()
        {
            if seen.insert(m.msg_id.clone()) {
                combined.push(m);
            }
        }

        if !target_msg_id.trim().is_empty() && !seen.contains(target_msg_id.trim()) {
            if let Some(target_msg) = self.get_message(cid, target_msg_id) {
                combined.push(target_msg);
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
        let sql = match kind {
            ConvMediaKind::PhotoVideo => {
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages
                 WHERE conv_id = ?1 AND msg_type IN ('chat.photo', 'chat.doodle', 'chat.gif', 'chat.video.msg', 'chat.video.live.msg')
                 ORDER BY timestamp_ms DESC,
                          CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                          msg_id DESC"
            }
            ConvMediaKind::File => {
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages
                 WHERE conv_id = ?1 AND msg_type = 'share.file'
                 ORDER BY timestamp_ms DESC,
                          CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                          msg_id DESC"
            }
            ConvMediaKind::Link | ConvMediaKind::Location => {
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages
                 WHERE conv_id = ?1
                 ORDER BY timestamp_ms DESC,
                          CASE WHEN msg_id != '' AND msg_id NOT GLOB '*[^0-9]*' THEN CAST(msg_id AS INTEGER) ELSE 0 END DESC,
                          msg_id DESC"
            }
        };
        let mut stmt = self
            .conn
            .prepare(sql)
            .map_err(|e| format!("prep load_conv_media: {e}"))?;
        let mut rows = stmt
            .query(params![conv_id.trim()])
            .map_err(|e| format!("query load_conv_media: {e}"))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| format!("step load_conv_media: {e}"))? {
            let Ok(m) = read_chat_message_row(row) else {
                continue;
            };
            if msg_matches_media_kind(&m, kind) {
                out.push(m);
                if out.len() >= cap {
                    break;
                }
            }
        }
        Ok(out)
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

pub fn msg_matches_media_kind(m: &ChatMessage, kind: ConvMediaKind) -> bool {
    match kind {
        ConvMediaKind::PhotoVideo => matches!(
            m.msg_type.as_str(),
            "chat.photo" | "chat.doodle" | "chat.gif" | "chat.video.msg" | "chat.video.live.msg"
        ),
        ConvMediaKind::File => m.msg_type == "share.file",
        ConvMediaKind::Location => {
            m.msg_type == "chat.location.new"
                || crate::map_view::extract_map_coords(&m.msg_type, &m.content, &m.file_url)
                    .is_some()
        }
        ConvMediaKind::Link => {
            let is_loc = m.msg_type == "chat.location.new"
                || crate::map_view::extract_map_coords(&m.msg_type, &m.content, &m.file_url)
                    .is_some();
            if is_loc {
                return false;
            }
            m.msg_type == "chat.recommended"
                || (m.msg_type == "webchat"
                    && (m.file_url.starts_with("https://")
                        || m.file_url.starts_with("http://")
                        || m.content.contains("https://")
                        || m.content.contains("http://")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{sanitize_profile_name, Storage};
    use crate::models::{ChatMessage, ConvMediaKind, Conversation, GlobalSearchScope};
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
    fn reconcile_fixes_bogus_timestamps_and_keeps_cloud_label() {
        let mut st = Storage::open_in_memory().expect("in-memory sqlite");
        st.upsert_conversations(&[
            Conversation {
                id: "u1".to_string(),
                peer_id: "1".to_string(),
                name: "Friend No Msgs".to_string(),
                is_group: false,
                is_pinned: false,
                last_message: "stale".to_string(),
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
        let u1 = convs.iter().find(|c| c.id == "u1").unwrap();
        assert_eq!(u1.last_ts, 0);
        assert_eq!(u1.last_message, "");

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
}
