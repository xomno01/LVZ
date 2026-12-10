<p align="center">
  <img src="assets/lvz_logo_animated.gif" width="128" height="128" alt="LVZ Logo" />
</p>

<h1 align="center">LVZ</h1>

<p align="center">
  <strong>Ultra-lightweight Native Rust Zalo PC Client for Windows</strong><br/>
  Zero Electron · Zero Chromium · Zero WebView2 · Native Multi-Account
</p>

---

## Highlights

- **Single tiny binary & installer:** Standalone `LVZ.exe` and Windows x64 Inno Setup installer `LVZ-Setup-0.8.2-x64.exe`.
- **Ultra-low memory footprint:** Measured **~36–55 MB** Task Manager `Working Set - Private` per account window (`eframe` / `egui` GPU UI + Tokio + `rustls` + `rusqlite`).
- **Native Windows OS integration:** Embedded multi-size `.ico`, system tray balloon notifications (`Shell_NotifyIconW`), sound alerts (`MessageBeep`), taskbar flashing (`FlashWindowEx`), native file dialogs, and `Ctrl+V` clipboard image paste.
- **Native Multi-Account:** Run unlimited independent Zalo accounts side-by-side in separate isolated profiles (`data/profiles/<name>`).
- **Multi-Style Theme Engine (`Ctrl+Shift+T`):** Switch instantly between 6 distinct GPU UI styles persisted per profile — **Obsidian Prism (Antigravity)**, **Zalo Classic**, **Nordic Slate**, **Warm Paper**, **Terminal Matrix**, and **Tokyo Night**.

## Features Implemented

- **Auth, Mobile-to-PC CrossDB Sync & Realtime Sync (v0.8.2):** QR login, persisted SQLite session (`zpw_sek`), Zalo WebSocket (`HTTP 101`, AES-GCM + GZIP decompression, auto-reconnect, `qCmds` & `ctrl_qCmds` offline/control queues with string `lastId`, `preIds` window, `bk_cmds` fallback & `none_ids_queue` safety), **Native Mobile-to-PC CrossDB Transfer Sync** (Windows CNG RSA-2048 ephemeral keypair + `/api/message/pull_mobile_msg` auto on login or via **Đồng bộ ĐT** + Zalo PC-matched clean backup downloader with domain-seeded cookie forwarding, manual HTTPS redirects, cancel-responsive retry backoff & status-tinted banner + AES-256-CBC/AES-128-CBC + XZ/LZMA decryption & extraction + WAL-safe in-memory & companion `-wal` CrossDB SQLite reader + binary `BinNet` attachment parser + `/api/znoise` ID mapping + O(1)-check bulk batch insert), automatic ghost conversation pruning, overflow-safe resizable sidebar & header layout, cross-device read/unread state (`/api/preloadconvers/get-last-seen` & `PUSH_STATUS`), archived chats, group member profile cache & backfill, group cloud + media store history (`/api/mediastore/preview`, `/api/mediastore/list`, `/api/media/oneone/list` on `media_store_send2me`), native pure-Rust **JPEG XL (`.jxl`)** image decoding (`jxl-oxide`) + bidirectional `/jxl/` ↔ `/jpg/` CDN resolution + expired (`Hết hạn`) vs transient (`Lỗi tải`) media labels with click-to-retry, **Đồng bộ sâu (Full Resync)**, and **Tải lịch sử / ảnh & file cũ hơn**.
- **Search, Visual Media Gallery, OpenStreetMap & Conversation Tools:** Full-history SQLite Unicode **in-chat search (`Ctrl+F`)** with `Tất cả / Ảnh/Video / File / Link / Vị trí` filters, responsive **visual thumbnail gallery** inside `Ảnh/Video` search results (viewport-culled lazy fetch, aspect-preserving crop, click to open Lightbox, `Tới tin` jump button, `Mở kho (Ctrl+I)` shortcut) + inline thumbnails in mixed results, `▲/▼` hit navigation, exact context-window jump & highlight + return-to-latest banner; **Global Search modal (`Ctrl+K`)** across conversations, messages, visual **Ảnh/Video** gallery, files, links + live phone number lookup (`/api/friend/profile/get`, `Nhắn tin ngay`); **Conversation Info & Media Drawer (`Ctrl+I`)** with 5 tabs (`Ảnh/Video` 3-column grid -> Lightbox, `File`, `Link`, `Vị trí`, `Thành viên` via `/api/group/getgi/v2`), pin/unpin (`/api/pinconvers/updatev2`), manual unread toggle (`/api/conv/addUnreadMark` & `/api/conv/removeUnreadMark`), `Chưa đọc` sidebar filter & context menu; **Interactive OpenStreetMap viewer & Location Picker/Sender** (`256×160` map preview cards on location messages, draggable zoomable `3×3` Slippy Map canvas, Nominatim search & Google Maps/OSM links); **Message Forward (`Chuyển tiếp`)** & **Delete-for-me (`Xóa`, `/api/message/delete` & `/api/group/deletemsg`)**.
- **Conversations & Media:** Friends, groups (with unknown group & member resolution), `Cloud của tôi`, pinned & unread markers, disk-cached circular avatars, static & animated stickers (`/api/message/sticker/sticker_detail`, sprite sheet animation, built-in Sticker Picker), Native Windows 11 full-color emoji rendering (Direct2D + DirectWrite + WIC) with categorized Emoji Picker, lazy CJK/Hangul Windows system font loading, clean Link Preview Cards & outgoing link sending (`/api/message/link` & `/api/group/sendlink`), in-app Image Lightbox (zoom, pan, prev/next photo, clipboard copy, native PNG save), chunked async file attachments matched to Zalo PC `26.11.20` (`/api/message/asyncfile/upload` + WebSocket `file_done` + `/api/message/asyncfile/msg` with upload progress & drag-and-drop file sending), photo/GIF/video/voice/file/location rich formatting, clipboard screenshot paste (`Ctrl+V`), quote/reply, 6 Zalo reactions, message Copy (`Chép`), `Ctrl+F` in-chat search, recall/undo & remote delete sync, typing & seen indicators.

## Current Limitations (Roadmap)

- End-to-end encryption (E2EE Signal / Sync V2) message decryption
- Voice/video calls (`ZaloCall.exe` bridge)
- Voice note recording, chunked `>100 MB` video upload, friend/group management modals

---

## Download & Install (Windows x64)

1. Download **`LVZ-Setup-0.8.2-x64.exe`** from the [Releases](https://github.com/xomno01/LVZ/releases) page.
2. Run the installer (installs to `%LocalAppData%\Programs\LVZ`, no administrator privileges required) and launch **LVZ** from Desktop or Start Menu.

---

## Multi-Account Usage

You can open as many Zalo accounts simultaneously as you need, each with its own SQLite database, session, avatar cache, and tray badge:

1. **From inside LVZ UI:** Click the **`+`** icon on the left navigation rail (or **`+ Thêm TK`** on the QR login screen) and launch a new profile (`acc2`, `acc3`, or a custom name like `work`).
2. **From shortcut or CLI:**
   ```powershell
   LVZ.exe --profile acc2
   LVZ.exe --profile work
   ```
   - Default profile data: `<app_dir>\data\`
   - Extra profile data: `<app_dir>\data\profiles\<name>\`

---

## Build from Source

Prerequisites: [Rust MSVC toolchain](https://rustup.rs/), Windows 10/11 SDK (`rc.exe`), and optionally [Inno Setup 6](https://jrsoftware.org/isinfo.php) to build the installer.

```powershell
# Run unit tests
cargo test

# Build release executable (target\release\LVZ.exe)
cargo build --release --bin LVZ

# Optional: build single-file Windows installer (dist\LVZ-Setup-0.8.2-x64.exe)
ISCC.exe installer\LVZ.iss
```
