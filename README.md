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

- **Single tiny binary & installer:** Standalone `LVZ.exe` (~**6.2 MB**) and Windows x64 Inno Setup installer `LVZ-Setup-0.3.0-x64.exe` (~**4.7 MB**).
- **Ultra-low memory footprint:** Measured **~36–48 MB** Task Manager `Working Set - Private` per account window (`eframe` / `egui` GPU UI + Tokio + `rustls` + `rusqlite`).
- **Native Windows OS integration:** Embedded multi-size `.ico`, system tray balloon notifications (`Shell_NotifyIconW`), sound alerts (`MessageBeep`), taskbar flashing (`FlashWindowEx`), native file dialogs, and `Ctrl+V` clipboard image paste.
- **Native Multi-Account:** Run unlimited independent Zalo accounts side-by-side in separate isolated profiles (`data/profiles/<name>`).

## Features Implemented

- **Auth & Realtime Sync (v0.3.0):** QR login, persisted SQLite session (`zpw_sek`), Zalo WebSocket (`HTTP 101`, AES-GCM + GZIP decompression, auto-reconnect, `qCmds` & `ctrl_qCmds` offline/control queues with string `lastId`, `preIds` window, `bk_cmds` fallback & `none_ids_queue` safety), cross-device read/unread state (`/api/preloadconvers/get-last-seen` & `PUSH_STATUS`), archived chats, group member profile cache & backfill, group cloud + media store history (`/api/mediastore/preview` & `/api/mediastore/list`), **Đồng bộ sâu (Full Resync)**, and **Tải lịch sử / ảnh & file cũ hơn**.
- **Conversations & Media:** Friends, groups (with unknown group & member resolution), `Cloud của tôi`, pinned & unread markers, disk-cached circular avatars, static & animated stickers (`/api/message/sticker/sticker_detail`, sprite sheet animation, built-in Sticker Picker), photo/GIF/video/voice/file/location/link rich message formatting, clipboard screenshot paste (`Ctrl+V`), quote/reply, reactions, recall/undo & remote delete sync, typing & seen indicators.

## Current Limitations (Roadmap)

- End-to-end encryption (E2EE Signal) message decryption
- Phone-to-PC 1-1 old plain-text history transfer (`pull_mobile_msg` / `get_crossdb`, which requires phone-side confirmation + RSA-2048 OAEP key exchange — older 1-1 messages not kept in Zalo's server queue remain on mobile)
- Voice/video calls (`ZaloCall.exe` bridge)
- Voice note recording, chunked `>100 MB` video upload, friend/group management modals

---

## Download & Install (Windows x64)

1. Download **`LVZ-Setup-0.3.0-x64.exe`** from the [Releases](https://github.com/xomno01/LVZ/releases) page.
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

# Optional: build single-file Windows installer (dist\LVZ-Setup-0.3.0-x64.exe)
ISCC.exe installer\LVZ.iss
```
