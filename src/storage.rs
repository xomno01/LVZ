//! Minimal SQLite local cache (`data/zalo_native.db`) with safe non-destructive schema migrations.

use crate::models::{ChatMessage, Conversation};
use rusqlite::{params, Connection};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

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
        s.reconcile_conversation_timestamps();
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
                CREATE TABLE IF NOT EXISTS kv (
                    k TEXT PRIMARY KEY,
                    v TEXT NOT NULL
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
                    avatar_url TEXT NOT NULL DEFAULT ''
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
                ",
            )
            .map_err(|e| format!("init schema: {e}"))?;

        for stmt in [
            "ALTER TABLE conversations ADD COLUMN is_pinned INTEGER NOT NULL DEFAULT 0",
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
                (SELECT m.content FROM messages m WHERE m.conv_id = conversations.id ORDER BY m.timestamp_ms DESC, m.msg_id DESC LIMIT 1),
                CASE
                    WHEN conversations.last_message = 'Lưu trữ đám mây cá nhân' THEN conversations.last_message
                    ELSE ''
                END
            );
            ",
        );
    }

    pub fn set_unread_marks(&self, unread_ids: &[String]) {
        for id in unread_ids {
            let _ = self.conn.execute(
                "UPDATE conversations SET unread_count = MAX(unread_count, 1) WHERE id = ?1",
                params![id],
            );
        }
    }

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
                "UPDATE conversations SET unread_count = 0 WHERE id = ?1",
                params![conv_id],
            )
            .map_err(|e| format!("clear_unread: {e}"))?;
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
        for item in rows {
            if let Ok(c) = item {
                out.push(c);
            }
        }
        Ok(out)
    }

    pub fn insert_message(&self, m: &ChatMessage) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO messages(msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type)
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
                    content = CASE WHEN excluded.content != '' THEN excluded.content ELSE messages.content END",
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

    pub fn get_message(&self, conv_id: &str, msg_id: &str) -> Option<ChatMessage> {
        self.conn
            .query_row(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages WHERE conv_id = ?1 AND (msg_id = ?2 OR cli_msg_id = ?2) LIMIT 1",
                params![conv_id, msg_id],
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
        let _ = self.conn.execute(
            "UPDATE messages SET content = '[Tin nhắn đã thu hồi]', thumb_url = '', file_url = '', msg_type = 'chat.undo'
             WHERE conv_id = ?1 AND (msg_id = ?2 OR cli_msg_id = ?2)",
            params![conv_id, msg_id],
        );
        self.get_message(conv_id, msg_id)
    }

    pub fn append_message_reaction(&self, conv_id: &str, msg_id: &str, emoji: &str) -> Option<ChatMessage> {
        if let Some(mut msg) = self.get_message(conv_id, msg_id) {
            if msg.reactions.is_empty() {
                msg.reactions = emoji.to_string();
            } else {
                msg.reactions = format!("{} {}", msg.reactions, emoji);
            }
            let _ = self.conn.execute(
                "UPDATE messages SET reactions = ?3 WHERE conv_id = ?1 AND msg_id = ?2",
                params![conv_id, msg.msg_id, msg.reactions],
            );
            return Some(msg);
        }
        None
    }

    pub fn update_message_thumb(&self, conv_id: &str, msg_id: &str, thumb_url: &str) -> Option<ChatMessage> {
        let _ = self.conn.execute(
            "UPDATE messages SET thumb_url = ?3 WHERE conv_id = ?1 AND (msg_id = ?2 OR cli_msg_id = ?2)",
            params![conv_id, msg_id, thumb_url],
        );
        self.get_message(conv_id, msg_id)
    }

    pub fn load_messages(&self, conv_id: &str, limit: usize) -> Result<Vec<ChatMessage>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT msg_id, cli_msg_id, conv_id, sender_id, sender_name, content, thumb_url, file_url, quote_preview, reactions, timestamp_ms, is_self, msg_type
                 FROM messages
                 WHERE conv_id = ?1
                 ORDER BY timestamp_ms DESC, msg_id DESC
                 LIMIT ?2",
            )
            .map_err(|e| format!("prep load_msg: {e}"))?;
        let rows = stmt
            .query_map(params![conv_id, limit as i64], |r| {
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
            })
            .map_err(|e| format!("query msg: {e}"))?;
        let mut out = Vec::new();
        for item in rows {
            if let Ok(m) = item {
                out.push(m);
            }
        }
        out.reverse();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{sanitize_profile_name, Storage};
    use crate::models::{ChatMessage, Conversation};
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
}
