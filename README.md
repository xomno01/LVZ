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

- **Single tiny binary & installer:** Standalone `LVZ.exe` (with embedded multi-size `.ico`, `VS_VERSION_INFO`, and Windows 10/11 `longPathAware` + ComCtl32 v6 manifest) and Windows x64 Inno Setup installer `LVZ-Setup-0.9.0-x64.exe`.
- **Ultra-low memory & disk footprint:** LRU-bounded UI & texture caches, isolated OpenStreetMap tile cache, `Arc`-shared message lists (zero per-frame clones), viewport-gated animations, and atomic compressed PNG disk thumbnails (`data/avatars/` auto-pruned at 120 MB) with automatic SQLite WAL truncation (`PRAGMA wal_checkpoint(TRUNCATE)`).
- **Security & reliability hardening (v0.9.0):** Per-profile Win32 single-instance mutex (`Local\LVZ_Profile_<name>`) with window activation, Windows **DPAPI** session encryption (`zpw_sek`) + full logout WAL/VACUUM & cache wipe, hardened non-Zalo HTTP client (DNS/redirect SSRF blocking + streamed body limits + 32 MiB WS inflate & 64 MiB LZMA dictionary caps), `webbrowser` `hardened` URL guard, DLL search-order hardening (`SetDefaultDllDirectories`), COM STA file dialogs (`IFileOpenDialog`/`IFileSaveDialog`), tray `TaskbarCreated` recovery + click-to-restore, and panic/startup error dialog with log capture.
- **Native Windows OS integration:** Embedded multi-size `.ico`, resilient system tray balloon notifications (`Shell_NotifyIconW`), sound alerts (`MessageBeep`), taskbar flashing (`FlashWindowEx`), off-UI-thread COM STA file dialogs, and IME-safe `Ctrl+V` clipboard paste.
- **Native Multi-Account:** Run unlimited independent Zalo accounts side-by-side in separate isolated profiles (`data/profiles/<name>`) with canonical profile name validation and duplicate-launch protection.
- **Multi-Style Theme Engine (`Ctrl+Shift+T`):** Switch instantly between GPU UI styles persisted per profile (including WCAG AA-verified **Obsidian Prism**, **Zalo Classic**, **Nordic Slate**, **Warm Paper**, **Terminal Matrix**, **Tokyo Night**, and **Pastel** themes).

## Features Implemented

- **Auth, Mobile-to-PC CrossDB Sync & Realtime Sync (v0.9.0):** QR login, DPAPI-encrypted SQLite session (`zpw_sek`) with offline-retry protection (transient network/5xx errors never wipe saved sessions), session-epoch isolation on logout/account switch, Zalo WebSocket (`HTTP 101`, AES-GCM + bounded GZIP/zlib decompression, connect/send timeouts, 75s zombie-socket watchdog, monotonic cursor persistence, `qCmds` & `ctrl_qCmds` offline/control queues), **Native Mobile-to-PC CrossDB Transfer Sync** (Windows CNG RSA-2048 ephemeral keypair + `/api/message/pull_mobile_msg` + MD5-verified backup downloader + in-place AES-256/128-CBC + streaming XZ/LZMA extraction with 64 MiB dict cap + UB-free `sqlite3_malloc64` WAL-safe CrossDB reader + private per-profile UUID WAL staging + 64-bit `BinNet` parser + bounded `/api/znoise` ID mapping + deterministic cross-chunk IDs & deduplicated batch insert), fail-loud transactional DB migrations, dedicated read-only SQLite handle for search/media reads, strict media/thumbnail URL validation, verified encrypted API error checking across all send/mutate handlers, `webchat` brace-text preservation, `chat.location.new` coordinate recovery, accurate `Link` media filtering, Lightbox automatic `file_url → thumb_url` fallback & retry, per-conversation drafts, request-ID-guarded search & history jumps, and dynamic antimeridian-safe OpenStreetMap tiles.
- **Search, Visual Media Gallery, OpenStreetMap & Conversation Tools:** Full-history SQLite Unicode **in-chat search (`Ctrl+F`)** with `Tất cả / Ảnh/Video / File / Link / Vị trí` filters, responsive **visual thumbnail gallery** inside `Ảnh/Video` search results (viewport-culled lazy fetch, aspect-preserving crop, click to open Lightbox, `Tới tin` jump button, `Mở kho (Ctrl+I)` shortcut) + inline thumbnails in mixed results, `▲/▼` hit navigation, exact context-window jump & highlight + return-to-latest banner; **Global Search modal (`Ctrl+K`)** across conversations, messages, visual **Ảnh/Video** gallery, files, links + live phone number lookup (`/api/friend/profile/get`, `Nhắn tin ngay`); **Conversation Info & Media Drawer (`Ctrl+I`)** with 5 tabs (`Ảnh/Video` 3-column grid -> Lightbox, `File`, `Link`, `Vị trí`, `Thành viên` via `/api/group/getgi/v2`), pin/unpin (`/api/pinconvers/updatev2`), manual unread toggle (`/api/conv/addUnreadMark` & `/api/conv/removeUnreadMark`), `Chưa đọc` sidebar filter & context menu; **Interactive OpenStreetMap viewer & Location Picker/Sender** (`256×160` map preview cards on location messages, draggable zoomable `3×3` Slippy Map canvas, Nominatim search & Google Maps/OSM links); **Message Forward (`Chuyển tiếp`)** & **Delete-for-me (`Xóa`, `/api/message/delete` & `/api/group/deletemsg`)**.
- **Conversations & Media:** Friends, groups (with unknown group & member resolution), `Cloud của tôi`, pinned & unread markers, disk-cached circular avatars, static & animated stickers (`/api/message/sticker/sticker_detail`, sprite sheet animation, built-in Sticker Picker), Native Windows 11 full-color emoji rendering (Direct2D + DirectWrite + WIC) with categorized Emoji Picker, lazy CJK/Hangul Windows system font loading, clean Link Preview Cards & outgoing link sending (`/api/message/link` & `/api/group/sendlink`), in-app Image Lightbox (zoom, pan, prev/next photo, clipboard copy, native PNG save), chunked async file attachments matched to Zalo PC `26.11.20` (`/api/message/asyncfile/upload` + WebSocket `file_done` + `/api/message/asyncfile/msg` with upload progress & drag-and-drop file sending), photo/GIF/video/voice/file/location rich formatting, clipboard screenshot paste (`Ctrl+V`), quote/reply, 6 Zalo reactions, message Copy (`Chép`), `Ctrl+F` in-chat search, recall/undo & remote delete sync, typing & seen indicators.

## Current Limitations (Roadmap)

- End-to-end encryption (E2EE Signal / Sync V2) message decryption
- Voice/video calls (`ZaloCall.exe` bridge)
- Voice note recording, chunked `>100 MB` video upload, friend/group management modals

---

## Download & Install (Windows x64)

1. Download **`LVZ-Setup-0.9.0-x64.exe`** from the [Releases](https://github.com/xomno01/LVZ/releases) page.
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

# Optional: build single-file Windows installer (dist\LVZ-Setup-0.9.0-x64.exe)
ISCC.exe installer\LVZ.iss
```
