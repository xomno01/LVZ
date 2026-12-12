//! Native Windows OS integrations with zero Electron/Chromium/child-process overhead:
//! - DLL search-order hardening (`SetDefaultDllDirectories`) & error dialogs (`MessageBoxW`)
//! - Per-profile single-instance Win32 named mutex (`ProfileInstanceGuard`)
//! - System tray + native Windows Toast/Balloon notifications (`Shell_NotifyIconW`) with
//!   `TaskbarCreated` recovery & click-to-restore
//! - Sound alert (`MessageBeep`) + Taskbar highlight (`FlashWindowEx`)
//! - Safe COM STA file pickers (`IFileOpenDialog` / `IFileSaveDialog`) with hardened fallback
//! - Clipboard screenshot / image paste (`arboard` -> PNG)
//! - Win32 DPAPI (`CryptProtectData` / `CryptUnprotectData`)

use image::{ImageFormat, RgbaImage};
use std::collections::VecDeque;
use std::ffi::{c_void, OsString};
use std::io::Cursor;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, BOOL, ERROR_ALREADY_EXISTS, HANDLE, HLOCAL, HWND,
    LPARAM, LRESULT, POINT, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WPARAM,
};
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcessId, GetCurrentThreadId,
};
use windows_sys::Win32::UI::Controls::Dialogs::{
    CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, FNERR_BUFFERTOOSMALL, OFN_EXPLORER,
    OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    FileOpenDialog, FileSaveDialog, Shell_NotifyIconW, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, NIF_ICON, NIF_INFO, NIF_MESSAGE,
    NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NIN_SELECT,
    NOTIFYICONDATAW, SIGDN_FILESYSPATH,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, BringWindowToTop, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, EnumWindows, FlashWindowEx, GetCursorPos, GetSystemMetrics, GetWindow,
    GetWindowLongPtrW, GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, LoadIconW, LoadImageW, MessageBoxW, PostMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TrackPopupMenuEx,
    FLASHWINFO, FLASHW_TIMERNOFG, FLASHW_TRAY, GWLP_USERDATA, GWL_EXSTYLE, GW_OWNER, HICON,
    HMENU, IDI_APPLICATION, IMAGE_ICON, LR_SHARED, MB_ICONERROR, MB_OK, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, SM_CXSMICON, SM_CYSMICON, SW_RESTORE, SW_SHOW, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP,
    WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

#[link(name = "user32")]
extern "system" {
    fn MessageBeep(uType: u32) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(lpJobAttributes: *const c_void, lpName: *const u16) -> HANDLE;
    fn SetInformationJobObject(
        hJob: HANDLE,
        jobObjectInformationClass: i32,
        lpJobObjectInformation: *const c_void,
        cbJobObjectInformationLength: u32,
    ) -> BOOL;
    fn AssignProcessToJobObject(hJob: HANDLE, hProcess: HANDLE) -> BOOL;
    fn MoveFileExW(
        lpExistingFileName: *const u16,
        lpNewFileName: *const u16,
        dwFlags: u32,
    ) -> BOOL;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: HWND,
        lpOperation: *const u16,
        lpFile: *const u16,
        lpParameters: *const u16,
        lpDirectory: *const u16,
        nShowCmd: i32,
    ) -> isize;
}

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_COPY_ALLOWED: u32 = 0x2;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
const ERROR_NOT_SAME_DEVICE: u32 = 17;
const SW_SHOWNORMAL: i32 = 1;
const MAX_WINDOWS_FILENAME_CHARS: usize = 180;

const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobIoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: JobIoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

/// RAII Win32 Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so any
/// assigned child process (e.g. `ZaloCall.exe`) is terminated by Windows even if the
/// parent crashes or exits abruptly.
pub struct CallJobObject {
    handle: HANDLE,
}

unsafe impl Send for CallJobObject {}
unsafe impl Sync for CallJobObject {}

impl CallJobObject {
    pub fn new_kill_on_close() -> Result<Self, String> {
        unsafe {
            let handle = CreateJobObjectW(null(), null());
            if handle.is_null() {
                let err = GetLastError();
                return Err(format!("CreateJobObjectW thất bại (Win32 error {err})"));
            }
            let job = Self { handle };
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job.handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const JobObjectExtendedLimitInformation as *const c_void,
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                let err = GetLastError();
                return Err(format!("SetInformationJobObject thất bại (Win32 error {err})"));
            }
            Ok(job)
        }
    }

    pub fn assign_process_raw(&self, process_handle: *mut c_void) -> Result<(), String> {
        if self.handle.is_null() || process_handle.is_null() {
            return Err("Handle Job Object hoặc tiến trình không hợp lệ.".to_string());
        }
        unsafe {
            if AssignProcessToJobObject(self.handle, process_handle) == 0 {
                let err = GetLastError();
                return Err(format!("AssignProcessToJobObject thất bại (Win32 error {err})"));
            }
        }
        Ok(())
    }
}

impl Drop for CallJobObject {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

const TRAY_ICON_ID: u32 = 1001;
const WM_TRAYICON: u32 = WM_APP + 1;
const TRAY_CMD_OPEN: u32 = 1;
const TRAY_CMD_TOGGLE_NOTIFY: u32 = 2;
const TRAY_CMD_OPEN_NOTIFY_SETTINGS: u32 = 3;
const TRAY_CMD_EXIT: u32 = 4;
const MAX_TRAY_ACTIONS: usize = 16;
// Verified from Windows SDK 10.0.26100.0 `shellapi.h`: NIN_KEYSELECT = NIN_SELECT | NINF_KEY (1).
const NIN_KEYSELECT_VAL: u32 = NIN_SELECT | 1;
// Verified from Windows SDK 10.0.26100.0 `winerror.h`: HRESULT_FROM_WIN32(ERROR_CANCELLED = 1223).
const HRESULT_ERROR_CANCELLED: i32 = 0x8007_04C7u32 as i32;

// Verified from Windows SDK 10.0.26100.0 `ShObjIdl_core.h`:
// - IID_IFileOpenDialog: {d57c7288-d4ad-4768-be02-9d969532d960}
// - IID_IFileSaveDialog: {84bccd23-5fde-4cdb-aea4-af64b83d78ab}
const IID_IFILE_OPEN_DIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
const IID_IFILE_SAVE_DIALOG: GUID = GUID::from_u128(0x84bccd23_5fde_4cdb_aea4_af64b83d78ab);

static ACTIVE_TRAY_HWND: AtomicUsize = AtomicUsize::new(0);
static FILE_DIALOG_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn utf16_fixed<const N: usize>(s: &str, out: &mut [u16; N]) {
    out.fill(0);
    if N <= 1 {
        return;
    }
    let mut idx = 0usize;
    for ch in s.chars() {
        if ch == '\0' {
            continue;
        }
        let mut tmp = [0u16; 2];
        let units = ch.encode_utf16(&mut tmp);
        if idx + units.len() >= N {
            break;
        }
        for u in units.iter().copied() {
            out[idx] = u;
            idx += 1;
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16()
        .filter(|&u| u != 0)
        .chain(std::iter::once(0))
        .collect()
}

fn path_to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .filter(|&u| u != 0)
        .chain(std::iter::once(0))
        .collect()
}

/// Sanitizes a single Windows filename while preserving Unicode/Vietnamese characters and
/// file extensions (including when truncating long filenames). Returns `""` if nothing valid remains.
pub fn sanitize_windows_filename(raw: &str) -> String {
    let last_seg = raw
        .rsplit(['/', '\\'])
        .find(|s| !s.trim().is_empty())
        .unwrap_or("");
    let filtered: String = last_seg
        .chars()
        .filter(|&ch| {
            !ch.is_ascii_control()
                && !matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        })
        .collect();
    let mut clean = filtered
        .trim_start()
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if clean.is_empty() || clean == "." || clean == ".." {
        return String::new();
    }

    let split_ext = |name: &str| -> Option<(String, String)> {
        let dot_idx = name.rfind('.')?;
        if dot_idx == 0 {
            return None;
        }
        let stem = name[..dot_idx].trim_end_matches(['.', ' ']);
        let ext = name[dot_idx + 1..].trim();
        if stem.is_empty()
            || ext.is_empty()
            || ext.chars().count() > 20
            || ext.chars().any(char::is_whitespace)
        {
            return None;
        }
        Some((stem.to_string(), ext.to_string()))
    };

    if clean.chars().count() > MAX_WINDOWS_FILENAME_CHARS {
        if let Some((stem, ext)) = split_ext(&clean) {
            let ext_chars = ext.chars().count();
            if ext_chars + 1 < MAX_WINDOWS_FILENAME_CHARS {
                let max_stem = MAX_WINDOWS_FILENAME_CHARS - 1 - ext_chars;
                let trunc_stem: String = stem
                    .chars()
                    .take(max_stem)
                    .collect::<String>()
                    .trim_end_matches(['.', ' '])
                    .to_string();
                clean = if trunc_stem.is_empty() {
                    format!("file.{ext}")
                } else {
                    format!("{trunc_stem}.{ext}")
                };
            } else {
                clean = clean
                    .chars()
                    .take(MAX_WINDOWS_FILENAME_CHARS)
                    .collect::<String>()
                    .trim_end_matches(['.', ' '])
                    .to_string();
            }
        } else {
            clean = clean
                .chars()
                .take(MAX_WINDOWS_FILENAME_CHARS)
                .collect::<String>()
                .trim_end_matches(['.', ' '])
                .to_string();
        }
    }

    if clean.is_empty() || clean == "." || clean == ".." {
        return String::new();
    }

    if crate::url_guard::is_windows_reserved_name(&clean) {
        if clean.chars().count() >= MAX_WINDOWS_FILENAME_CHARS {
            if let Some((stem, ext)) = split_ext(&clean) {
                let ext_chars = ext.chars().count();
                if ext_chars + 2 < MAX_WINDOWS_FILENAME_CHARS {
                    let max_stem = MAX_WINDOWS_FILENAME_CHARS - 2 - ext_chars;
                    let trunc_stem: String = stem
                        .chars()
                        .take(max_stem)
                        .collect::<String>()
                        .trim_end_matches(['.', ' '])
                        .to_string();
                    clean = format!("_{trunc_stem}.{ext}");
                } else {
                    clean.insert(0, '_');
                }
            } else {
                clean = clean
                    .chars()
                    .take(MAX_WINDOWS_FILENAME_CHARS.saturating_sub(1))
                    .collect();
                clean.insert(0, '_');
            }
        } else {
            clean.insert(0, '_');
        }
    }

    clean
}

/// Restricts Windows dynamic DLL search order to `%SystemRoot%\System32` (CWE-427 mitigation)
/// so CWD or downloaded folders are never searched for delay-loaded DLLs.
pub fn harden_dll_search_order() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
}

/// Displays a native Win32 error dialog (`MessageBoxW` with `MB_ICONERROR | MB_OK`).
pub fn show_error_dialog(title: &str, message: &str) {
    let title_w = to_wide_null(title);
    let msg_w = to_wide_null(message);
    unsafe {
        MessageBoxW(
            null_mut(),
            msg_w.as_ptr(),
            title_w.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Best-effort removal of the active process tray icon during panic/abort so no orphan icon remains.
pub fn cleanup_tray_icon_on_abort() {
    let raw = ACTIVE_TRAY_HWND.swap(0, Ordering::AcqRel);
    if raw != 0 {
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = raw as HWND;
            nid.uID = TRAY_ICON_ID;
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }
}

fn canonical_profile_key(profile: Option<&str>) -> String {
    let raw = profile.map_or("", str::trim);
    if raw.is_empty() || raw.eq_ignore_ascii_case("default") {
        return "default".to_string();
    }
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() || clean == "default" {
        "default".to_string()
    } else {
        clean
    }
}

fn profile_mutex_name(profile: Option<&str>) -> String {
    format!("Local\\LVZ_Profile_{}", canonical_profile_key(profile))
}

fn strip_unread_prefix(title: &str) -> &str {
    if let Some(after_open) = title.strip_prefix('(') {
        if let Some((digits, rest)) = after_open.split_once(") ") {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return rest;
            }
        }
    }
    title
}

fn window_title_matches_profile(title: &str, profile: Option<&str>) -> bool {
    let rest = strip_unread_prefix(title.trim());
    let key = canonical_profile_key(profile);
    if key == "default" {
        rest == "LVZ" || rest.starts_with("LVZ —") || rest.starts_with("LVZ -")
    } else {
        let prefix = format!("lvz [{key}]");
        let rest_lower = rest.to_ascii_lowercase();
        rest_lower == prefix || rest_lower.starts_with(&format!("{prefix} "))
    }
}

struct FindProfileWindowCtx {
    self_pid: u32,
    profile_key: String,
    found: HWND,
}

unsafe extern "system" fn enum_find_profile_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut FindProfileWindowCtx);
    let mut win_pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut win_pid);
    if win_pid == ctx.self_pid || IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    if !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & WS_EX_TOOLWINDOW) != 0 {
        return 1;
    }
    let mut title_buf = [0u16; 256];
    let len = GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32);
    if len <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
    let target = if ctx.profile_key == "default" {
        None
    } else {
        Some(ctx.profile_key.as_str())
    };
    if window_title_matches_profile(&title, target) {
        ctx.found = hwnd;
        return 0;
    }
    1
}

fn activate_existing_profile_window(profile: Option<&str>) {
    unsafe {
        let mut ctx = FindProfileWindowCtx {
            self_pid: GetCurrentProcessId(),
            profile_key: canonical_profile_key(profile),
            found: null_mut(),
        };
        EnumWindows(
            Some(enum_find_profile_window),
            &mut ctx as *mut FindProfileWindowCtx as LPARAM,
        );
        if !ctx.found.is_null() {
            if IsIconic(ctx.found) != 0 {
                ShowWindow(ctx.found, SW_RESTORE);
            }
            SetForegroundWindow(ctx.found);
        }
    }
}

/// Process-lifetime Win32 named mutex guard preventing two LVZ instances from sharing the same
/// profile DB, session tokens, and WebSocket connection concurrently.
pub struct ProfileInstanceGuard {
    handle: HANDLE,
}

impl ProfileInstanceGuard {
    /// Acquires `Local\LVZ_Profile_<lowercase_canonical>`.
    /// Returns `Ok(Some(guard))` if this process is the sole owner for the profile,
    /// `Ok(None)` if another instance is already running (after activating its window),
    /// or `Err(...)` if `CreateMutexW` fails.
    pub fn acquire(profile: Option<&str>) -> Result<Option<Self>, String> {
        let mutex_name = profile_mutex_name(profile);
        let name_w = to_wide_null(&mutex_name);
        unsafe {
            let handle = CreateMutexW(null(), 0, name_w.as_ptr());
            let last_err = GetLastError();
            if handle.is_null() {
                return Err(format!(
                    "CreateMutexW({mutex_name}) thất bại (Win32 error {last_err})"
                ));
            }
            if last_err == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                activate_existing_profile_window(profile);
                return Ok(None);
            }
            Ok(Some(Self { handle }))
        }
    }
}

impl Drop for ProfileInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleNotifications,
    OpenNotificationSettings,
}

fn is_tray_activate_event(event: u32) -> bool {
    matches!(
        event,
        WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK | NIN_SELECT | NIN_KEYSELECT_VAL
    )
}

fn is_tray_context_menu_event(event: u32) -> bool {
    matches!(event, WM_RBUTTONUP | WM_CONTEXTMENU)
}

struct TrayWindowState {
    tray_added: AtomicBool,
    notifications_enabled: AtomicBool,
    hicon_raw: usize,
    taskbar_created_msg: u32,
    tip_utf16: [u16; 128],
    pending_actions: Mutex<VecDeque<TrayAction>>,
}

impl TrayWindowState {
    fn push_action(&self, action: TrayAction) {
        if let Ok(mut q) = self.pending_actions.lock() {
            if q.len() >= MAX_TRAY_ACTIONS {
                q.pop_front();
            }
            q.push_back(action);
        }
    }

    fn drain_actions(&self) -> Vec<TrayAction> {
        self.pending_actions
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

struct PopupMenuGuard(HMENU);

impl Drop for PopupMenuGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                DestroyMenu(self.0);
            }
            self.0 = null_mut();
        }
    }
}

unsafe fn add_tray_icon_raw(hwnd: HWND, state: &TrayWindowState) -> bool {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    nid.uCallbackMessage = WM_TRAYICON;
    nid.hIcon = state.hicon_raw as HICON;
    nid.szTip = state.tip_utf16;
    let ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
    state.tray_added.store(ok, Ordering::Release);
    if ok {
        ACTIVE_TRAY_HWND.store(hwnd as usize, Ordering::Release);
    }
    ok
}

fn restore_and_focus_self_window() {
    let hwnd = find_self_window_hwnd();
    if !hwnd.is_null() {
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else if IsWindowVisible(hwnd) == 0 {
                ShowWindow(hwnd, SW_SHOW);
            }
            BringWindowToTop(hwnd);
            SetForegroundWindow(hwnd);
        }
    }
}

unsafe fn show_tray_context_menu(hwnd: HWND, state: &TrayWindowState) {
    let hmenu = CreatePopupMenu();
    if hmenu.is_null() {
        return;
    }
    let _menu_guard = PopupMenuGuard(hmenu);

    let open_label = to_wide_null("Mở LVZ");
    let notify_label = to_wide_null("Thông báo Windows");
    let settings_label = to_wide_null("Cài đặt thông báo...");
    let exit_label = to_wide_null("Thoát LVZ");

    let notify_flags = MF_STRING
        | if state.notifications_enabled.load(Ordering::Acquire) {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };

    AppendMenuW(hmenu, MF_STRING, TRAY_CMD_OPEN as usize, open_label.as_ptr());
    AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
    AppendMenuW(hmenu, notify_flags, TRAY_CMD_TOGGLE_NOTIFY as usize, notify_label.as_ptr());
    AppendMenuW(
        hmenu,
        MF_STRING,
        TRAY_CMD_OPEN_NOTIFY_SETTINGS as usize,
        settings_label.as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
    AppendMenuW(hmenu, MF_STRING, TRAY_CMD_EXIT as usize, exit_label.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    if GetCursorPos(&mut pt) == 0 {
        return;
    }

    // Per MSDN TrackPopupMenuEx requirements, the hidden owner window must be foregrounded
    // and followed by WM_NULL so the menu dismisses properly when clicking outside.
    SetForegroundWindow(hwnd);
    let selected = TrackPopupMenuEx(
        hmenu,
        TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        hwnd,
        null(),
    ) as u32;
    PostMessageW(hwnd, WM_NULL, 0, 0);

    match selected {
        TRAY_CMD_OPEN => {
            restore_and_focus_self_window();
        }
        TRAY_CMD_TOGGLE_NOTIFY => {
            let cur = state.notifications_enabled.load(Ordering::Acquire);
            state.notifications_enabled.store(!cur, Ordering::Release);
            state.push_action(TrayAction::ToggleNotifications);
        }
        TRAY_CMD_OPEN_NOTIFY_SETTINGS => {
            state.push_action(TrayAction::OpenNotificationSettings);
            restore_and_focus_self_window();
        }
        TRAY_CMD_EXIT => {
            let main_hwnd = find_self_window_hwnd();
            if !main_hwnd.is_null() {
                PostMessageW(main_hwnd, WM_CLOSE, 0, 0);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayWindowState;
    if msg == WM_NCDESTROY {
        if !ptr.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Arc::from_raw(ptr));
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    if !ptr.is_null() {
        let state = &*ptr;
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            state.tray_added.store(false, Ordering::Release);
            let _ = add_tray_icon_raw(hwnd, state);
            return 0;
        }
        if msg == WM_TRAYICON {
            let event = (lparam as u32) & 0xFFFF;
            if is_tray_activate_event(event) {
                restore_and_focus_self_window();
                return 0;
            }
            if is_tray_context_menu_event(event) {
                show_tray_context_menu(hwnd, state);
                return 0;
            }
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct WinNotifier {
    hwnd: HWND,
    state: Arc<TrayWindowState>,
    creator_tid: u32,
}

impl WinNotifier {
    pub fn new() -> Self {
        let tip_label = match crate::storage::Storage::active_profile() {
            Some(p) => format!("LVZ [{p}]"),
            None => "LVZ".to_string(),
        };
        let mut tip_utf16 = [0u16; 128];
        utf16_fixed(&tip_label, &mut tip_utf16);

        unsafe {
            let hinst = GetModuleHandleW(null_mut());
            let taskbar_created_w = to_wide_null("TaskbarCreated");
            let taskbar_created_msg = RegisterWindowMessageW(taskbar_created_w.as_ptr());

            let cls_name = to_wide_null("LVZTrayMsgWnd");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null_mut(),
                lpszClassName: cls_name.as_ptr(),
            };
            RegisterClassW(&wc);

            // Hidden top-level window (WS_OVERLAPPED without WS_VISIBLE, parent = NULL) so it
            // receives HWND_BROADCAST `TaskbarCreated` when explorer.exe restarts.
            let hwnd = CreateWindowExW(
                0,
                cls_name.as_ptr(),
                cls_name.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinst,
                null_mut(),
            );

            let sm_cx = GetSystemMetrics(SM_CXSMICON).max(16);
            let sm_cy = GetSystemMetrics(SM_CYSMICON).max(16);
            let mut hicon: HICON = LoadImageW(
                hinst,
                std::ptr::without_provenance::<u16>(1),
                IMAGE_ICON,
                sm_cx,
                sm_cy,
                LR_SHARED,
            );
            if hicon.is_null() {
                hicon = LoadIconW(hinst, std::ptr::without_provenance::<u16>(1));
            }
            if hicon.is_null() {
                hicon = LoadIconW(null_mut(), IDI_APPLICATION);
            }

            let state = Arc::new(TrayWindowState {
                tray_added: AtomicBool::new(false),
                notifications_enabled: AtomicBool::new(true),
                hicon_raw: hicon as usize,
                taskbar_created_msg,
                tip_utf16,
                pending_actions: Mutex::new(VecDeque::new()),
            });
            if !hwnd.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::into_raw(Arc::clone(&state)) as isize);
            }

            let mut notifier = Self {
                hwnd,
                state,
                creator_tid: GetCurrentThreadId(),
            };
            notifier.ensure_tray_icon();
            notifier
        }
    }

    fn ensure_tray_icon(&mut self) {
        if self.hwnd.is_null() || self.state.tray_added.load(Ordering::Acquire) {
            return;
        }
        unsafe {
            let _ = add_tray_icon_raw(self.hwnd, &self.state);
        }
    }

    pub fn set_notifications_enabled(&self, enabled: bool) {
        self.state
            .notifications_enabled
            .store(enabled, Ordering::Release);
    }

    pub fn drain_actions(&self) -> Vec<TrayAction> {
        self.state.drain_actions()
    }

    #[allow(dead_code)]
    pub fn notify(&mut self, title: &str, body: &str, play_sound: bool) {
        self.notify_with_options(title, body, play_sound, true);
    }

    pub fn notify_with_options(
        &mut self,
        title: &str,
        body: &str,
        play_sound: bool,
        flash_taskbar: bool,
    ) {
        self.ensure_tray_icon();
        if self.hwnd.is_null() || !self.state.tray_added.load(Ordering::Acquire) {
            if play_sound {
                unsafe {
                    MessageBeep(0x00000040);
                }
            }
            if flash_taskbar {
                flash_app_window();
            }
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_INFO | NIF_TIP | NIF_ICON | NIF_MESSAGE;
            nid.uCallbackMessage = WM_TRAYICON;
            nid.hIcon = self.state.hicon_raw as HICON;
            nid.dwInfoFlags = NIIF_INFO;
            nid.szTip = self.state.tip_utf16;
            utf16_fixed(title, &mut nid.szInfoTitle);
            utf16_fixed(body, &mut nid.szInfo);
            if Shell_NotifyIconW(NIM_MODIFY, &nid) == 0 {
                // Explorer/shell likely restarted without delivering TaskbarCreated yet; re-add and retry.
                self.state.tray_added.store(false, Ordering::Release);
                self.ensure_tray_icon();
                if self.state.tray_added.load(Ordering::Acquire) {
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
                }
            }
            if play_sound {
                MessageBeep(0x00000040);
            }
        }
        if flash_taskbar {
            flash_app_window();
        }
    }
}

impl Drop for WinNotifier {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                let _ = ACTIVE_TRAY_HWND.compare_exchange(
                    self.hwnd as usize,
                    0,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
                if self.state.tray_added.swap(false, Ordering::AcqRel) {
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = self.hwnd;
                    nid.uID = TRAY_ICON_ID;
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                if GetCurrentThreadId() == self.creator_tid {
                    DestroyWindow(self.hwnd);
                } else {
                    PostMessageW(self.hwnd, WM_CLOSE, 0, 0);
                }
            }
        }
    }
}

struct FindHwndCtx {
    pid: u32,
    tray_hwnd: usize,
    best: HWND,
    fallback: HWND,
    hidden_fallback: HWND,
}

unsafe extern "system" fn enum_find_self_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut FindHwndCtx);
    if hwnd as usize == ctx.tray_hwnd {
        return 1;
    }
    let mut win_pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut win_pid);
    if win_pid == ctx.pid {
        let is_unowned = GetWindow(hwnd, GW_OWNER).is_null();
        let is_tool = (GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW) != 0;
        if IsWindowVisible(hwnd) != 0 {
            if ctx.fallback.is_null() {
                ctx.fallback = hwnd;
            }
            if is_unowned && !is_tool {
                ctx.best = hwnd;
                return 0;
            }
        } else if ctx.hidden_fallback.is_null() && is_unowned && !is_tool {
            let mut title_buf = [0u16; 16];
            if GetWindowTextW(hwnd, title_buf.as_mut_ptr(), title_buf.len() as i32) > 0 {
                ctx.hidden_fallback = hwnd;
            }
        }
    }
    1
}

pub fn find_self_window_hwnd() -> HWND {
    unsafe {
        let mut ctx = FindHwndCtx {
            pid: GetCurrentProcessId(),
            tray_hwnd: ACTIVE_TRAY_HWND.load(Ordering::Acquire),
            best: null_mut(),
            fallback: null_mut(),
            hidden_fallback: null_mut(),
        };
        EnumWindows(
            Some(enum_find_self_window),
            &mut ctx as *mut FindHwndCtx as LPARAM,
        );
        if !ctx.best.is_null() {
            ctx.best
        } else if !ctx.fallback.is_null() {
            ctx.fallback
        } else {
            ctx.hidden_fallback
        }
    }
}

pub fn flash_app_window() {
    let hwnd = find_self_window_hwnd();
    if !hwnd.is_null() {
        unsafe {
            let fwi = FLASHWINFO {
                cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                hwnd,
                dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                uCount: 4,
                dwTimeout: 0,
            };
            FlashWindowEx(&fwi);
        }
    }
}

struct DialogFlightGuard;

impl DialogFlightGuard {
    fn try_acquire() -> Option<Self> {
        FILE_DIALOG_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for DialogFlightGuard {
    fn drop(&mut self) {
        FILE_DIALOG_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[repr(C)]
struct ComDlgFilterSpec {
    psz_name: *const u16,
    psz_spec: *const u16,
}

struct ComStaGuard;

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        unsafe {
            CoUninitialize();
        }
    }
}

struct ComPtr(*mut c_void);

impl Drop for ComPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                    std::mem::transmute(com_slot(self.0, 2));
                let _ = release(self.0);
            }
            self.0 = null_mut();
        }
    }
}

struct CoTaskMemStr(*mut u16);

impl Drop for CoTaskMemStr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CoTaskMemFree(self.0 as *const c_void);
            }
            self.0 = null_mut();
        }
    }
}

#[inline]
unsafe fn com_slot(obj: *mut c_void, idx: usize) -> *const c_void {
    let vtbl = *(obj as *const *const *const c_void);
    *vtbl.add(idx)
}

enum ComDialogOutcome {
    Selected(PathBuf),
    Cancelled,
    ComUnavailable,
}

fn sanitize_filter_pairs(filter_pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    filter_pairs
        .iter()
        .filter_map(|(label, pat)| {
            let clean_label: String = label.chars().filter(|&c| c != '\0').collect();
            let clean_pat: String = pat.chars().filter(|&c| c != '\0').collect();
            if clean_pat.trim().is_empty() {
                None
            } else {
                let final_label = if clean_label.trim().is_empty() {
                    clean_pat.clone()
                } else {
                    clean_label
                };
                Some((final_label, clean_pat))
            }
        })
        .collect()
}

fn build_legacy_filter_utf16(filter_pairs: &[(&str, &str)]) -> Option<Vec<u16>> {
    let clean = sanitize_filter_pairs(filter_pairs);
    if clean.is_empty() {
        return None;
    }
    let mut filter_utf16: Vec<u16> = Vec::new();
    for (label, pat) in clean {
        filter_utf16.extend(label.encode_utf16());
        filter_utf16.push(0);
        filter_utf16.extend(pat.encode_utf16());
        filter_utf16.push(0);
    }
    filter_utf16.push(0);
    Some(filter_utf16)
}

fn sanitize_save_png_filename(default_name: &str) -> String {
    let sanitized = crate::url_guard::sanitize_filename_component(default_name);
    if sanitized.trim().is_empty() {
        "lvz-image.png".to_string()
    } else if sanitized.to_ascii_lowercase().ends_with(".png") {
        sanitized
    } else {
        format!("{sanitized}.png")
    }
}

fn run_com_file_dialog_sta(
    is_save: bool,
    title: String,
    filters: Vec<(String, String)>,
    default_name: Option<String>,
    default_ext: Option<String>,
) -> ComDialogOutcome {
    unsafe {
        let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if hr == S_OK || hr == S_FALSE {
            let _guard = ComStaGuard;
            return com_file_dialog_inner(
                is_save,
                &title,
                &filters,
                default_name.as_deref(),
                default_ext.as_deref(),
            );
        }
        if hr == RPC_E_CHANGED_MODE {
            // Current thread is already MTA; run COM file dialog on a dedicated STA thread.
            return std::thread::spawn(move || {
                let sub_hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                if sub_hr != S_OK && sub_hr != S_FALSE {
                    return ComDialogOutcome::ComUnavailable;
                }
                let _guard = ComStaGuard;
                com_file_dialog_inner(
                    is_save,
                    &title,
                    &filters,
                    default_name.as_deref(),
                    default_ext.as_deref(),
                )
            })
            .join()
            .unwrap_or(ComDialogOutcome::ComUnavailable);
        }
        ComDialogOutcome::ComUnavailable
    }
}

unsafe fn com_file_dialog_inner(
    is_save: bool,
    title: &str,
    filters: &[(String, String)],
    default_name: Option<&str>,
    default_ext: Option<&str>,
) -> ComDialogOutcome {
    let clsid = if is_save {
        &FileSaveDialog
    } else {
        &FileOpenDialog
    };
    let iid = if is_save {
        &IID_IFILE_SAVE_DIALOG
    } else {
        &IID_IFILE_OPEN_DIALOG
    };

    let mut dlg_raw: *mut c_void = null_mut();
    let hr = CoCreateInstance(clsid, null_mut(), CLSCTX_INPROC_SERVER, iid, &mut dlg_raw);
    if hr < 0 || dlg_raw.is_null() {
        return ComDialogOutcome::ComUnavailable;
    }
    let dlg = ComPtr(dlg_raw);

    // Verified against Windows SDK 10.0.26100.0 `ShObjIdl_core.h` `IFileDialogVtbl`:
    // 3=Show, 4=SetFileTypes, 5=SetFileTypeIndex, 9=SetOptions, 10=GetOptions,
    // 15=SetFileName, 17=SetTitle, 20=GetResult, 22=SetDefaultExtension.
    let get_options: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 =
        std::mem::transmute(com_slot(dlg.0, 10));
    let set_options: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
        std::mem::transmute(com_slot(dlg.0, 9));
    let mut opts: u32 = 0;
    if get_options(dlg.0, &mut opts) >= 0 {
        opts |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_NOCHANGEDIR;
        if is_save {
            opts |= FOS_OVERWRITEPROMPT;
        } else {
            opts |= FOS_FILEMUSTEXIST;
        }
        let _ = set_options(dlg.0, opts);
    }

    if !filters.is_empty() {
        let wide_pairs: Vec<(Vec<u16>, Vec<u16>)> = filters
            .iter()
            .map(|(label, pat)| (to_wide_null(label), to_wide_null(pat)))
            .collect();
        let specs: Vec<ComDlgFilterSpec> = wide_pairs
            .iter()
            .map(|(label_w, pat_w)| ComDlgFilterSpec {
                psz_name: label_w.as_ptr(),
                psz_spec: pat_w.as_ptr(),
            })
            .collect();
        let set_file_types: unsafe extern "system" fn(
            *mut c_void,
            u32,
            *const ComDlgFilterSpec,
        ) -> i32 = std::mem::transmute(com_slot(dlg.0, 4));
        if set_file_types(dlg.0, specs.len() as u32, specs.as_ptr()) >= 0 {
            let set_file_type_index: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(com_slot(dlg.0, 5));
            let _ = set_file_type_index(dlg.0, 1);
        }
    }

    let title_w = to_wide_null(title);
    let set_title: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
        std::mem::transmute(com_slot(dlg.0, 17));
    let _ = set_title(dlg.0, title_w.as_ptr());

    if let Some(name) = default_name {
        let name_w = to_wide_null(name);
        let set_file_name: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
            std::mem::transmute(com_slot(dlg.0, 15));
        let _ = set_file_name(dlg.0, name_w.as_ptr());
    }

    if let Some(ext) = default_ext {
        let ext_w = to_wide_null(ext);
        let set_def_ext: unsafe extern "system" fn(*mut c_void, *const u16) -> i32 =
            std::mem::transmute(com_slot(dlg.0, 22));
        let _ = set_def_ext(dlg.0, ext_w.as_ptr());
    }

    // Pass hwndOwner = NULL to avoid cross-thread AttachThreadInput modal deadlocks.
    let show: unsafe extern "system" fn(*mut c_void, HWND) -> i32 =
        std::mem::transmute(com_slot(dlg.0, 3));
    let hr_show = show(dlg.0, null_mut());
    if hr_show == HRESULT_ERROR_CANCELLED || hr_show < 0 {
        return ComDialogOutcome::Cancelled;
    }

    let mut item_raw: *mut c_void = null_mut();
    let get_result: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
        std::mem::transmute(com_slot(dlg.0, 20));
    if get_result(dlg.0, &mut item_raw) < 0 || item_raw.is_null() {
        return ComDialogOutcome::Cancelled;
    }
    let item = ComPtr(item_raw);

    // IShellItem::GetDisplayName (slot 5)
    let mut path_ptr: *mut u16 = null_mut();
    let get_display_name: unsafe extern "system" fn(*mut c_void, i32, *mut *mut u16) -> i32 =
        std::mem::transmute(com_slot(item.0, 5));
    if get_display_name(item.0, SIGDN_FILESYSPATH, &mut path_ptr) < 0 || path_ptr.is_null() {
        return ComDialogOutcome::Cancelled;
    }
    let path_mem = CoTaskMemStr(path_ptr);

    let mut len = 0usize;
    while *path_mem.0.add(len) != 0 {
        len += 1;
    }
    if len == 0 {
        return ComDialogOutcome::Cancelled;
    }
    let slice = std::slice::from_raw_parts(path_mem.0, len);
    ComDialogOutcome::Selected(PathBuf::from(OsString::from_wide(slice)))
}

fn legacy_pick_file_dialog(title: &str, filter_pairs: &[(&str, &str)]) -> Option<PathBuf> {
    let filter_utf16 = build_legacy_filter_utf16(filter_pairs);
    let title_w = to_wide_null(title);

    for buf_len in [4096usize, 32768usize] {
        let mut file_buf = vec![0u16; buf_len];
        unsafe {
            let mut ofn: OPENFILENAMEW = std::mem::zeroed();
            ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
            ofn.hwndOwner = null_mut();
            ofn.lpstrFilter = filter_utf16.as_ref().map_or(null(), |v| v.as_ptr());
            ofn.nFilterIndex = if filter_utf16.is_some() { 1 } else { 0 };
            ofn.lpstrFile = file_buf.as_mut_ptr();
            ofn.nMaxFile = file_buf.len() as u32;
            ofn.lpstrTitle = title_w.as_ptr();
            ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

            if GetOpenFileNameW(&mut ofn) != 0 {
                let end = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
                if end > 0 {
                    return Some(PathBuf::from(OsString::from_wide(&file_buf[..end])));
                }
                return None;
            }
            let err = CommDlgExtendedError();
            if err != FNERR_BUFFERTOOSMALL {
                return None;
            }
        }
    }
    None
}

fn legacy_save_file_dialog(
    title: &str,
    default_name: &str,
    default_ext: Option<&str>,
    filter_pairs: &[(&str, &str)],
) -> Result<Option<PathBuf>, String> {
    let filter_utf16 = build_legacy_filter_utf16(filter_pairs);
    let mut file_buf = [0u16; 2048];
    utf16_fixed(default_name, &mut file_buf);

    let title_w = to_wide_null(title);
    let def_ext_w = default_ext.filter(|s| !s.is_empty()).map(to_wide_null);
    unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = null_mut();
        ofn.lpstrFilter = filter_utf16.as_ref().map_or(null(), |v| v.as_ptr());
        ofn.nFilterIndex = if filter_utf16.is_some() { 1 } else { 0 };
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.lpstrDefExt = def_ext_w.as_ref().map_or(null(), |v| v.as_ptr());
        ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

        if GetSaveFileNameW(&mut ofn) != 0 {
            let end = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
            if end > 0 {
                Ok(Some(PathBuf::from(OsString::from_wide(&file_buf[..end]))))
            } else {
                Ok(None)
            }
        } else {
            let err = CommDlgExtendedError();
            if err == 0 {
                Ok(None)
            } else {
                Err(format!(
                    "Hộp thoại lưu tệp gặp lỗi hệ thống (CommDlg 0x{err:04X})."
                ))
            }
        }
    }
}

fn legacy_save_png_dialog(stem: &str) -> Result<Option<PathBuf>, String> {
    legacy_save_file_dialog(
        "Lưu hình ảnh từ LVZ",
        stem,
        Some("png"),
        &[("Hình ảnh PNG (*.png)", "*.png")],
    )
}

pub fn pick_file_dialog(title: &str, filter_pairs: &[(&str, &str)]) -> Option<PathBuf> {
    let _flight = DialogFlightGuard::try_acquire()?;
    let filters = sanitize_filter_pairs(filter_pairs);
    match run_com_file_dialog_sta(false, title.to_string(), filters, None, None) {
        ComDialogOutcome::Selected(path) => Some(path),
        ComDialogOutcome::Cancelled => None,
        ComDialogOutcome::ComUnavailable => legacy_pick_file_dialog(title, filter_pairs),
    }
}

pub fn pick_photo_file() -> Option<PathBuf> {
    pick_file_dialog(
        "Chọn hình ảnh để gửi qua LVZ",
        &[
            (
                "Hình ảnh (*.png;*.jpg;*.jpeg;*.webp;*.gif)",
                "*.png;*.jpg;*.jpeg;*.webp;*.gif",
            ),
            ("Tất cả tệp (*.*)", "*.*"),
        ],
    )
}

pub fn pick_any_file() -> Option<PathBuf> {
    pick_file_dialog(
        "Chọn tệp đính kèm để gửi qua LVZ",
        &[("Tất cả tệp (*.*)", "*.*")],
    )
}

#[allow(dead_code)]
pub fn read_clipboard_image_png() -> Option<(Vec<u8>, u32, u32)> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let img_data = cb.get_image().ok()?;
    let w = img_data.width as u32;
    let h = img_data.height as u32;
    let rgba = RgbaImage::from_raw(w, h, img_data.bytes.into_owned())?;
    let mut cursor = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut cursor, ImageFormat::Png)
        .ok()?;
    Some((cursor.into_inner(), w, h))
}

pub fn copy_image_rgba_to_clipboard(width: usize, height: usize, rgba: &[u8]) -> Result<(), String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| format!("Không mở được clipboard: {e}"))?;
    cb.set_image(arboard::ImageData {
        width,
        height,
        bytes: std::borrow::Cow::Borrowed(rgba),
    })
    .map_err(|e| format!("Không chép được ảnh vào clipboard: {e}"))
}

pub fn save_image_png_dialog(
    default_name: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Option<PathBuf>, String> {
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4));
    if width == 0 || height == 0 || expected_len != Some(rgba.len()) {
        return Err("Dữ liệu RGBA ảnh không hợp lệ.".to_string());
    }

    let Some(_flight) = DialogFlightGuard::try_acquire() else {
        return Ok(None);
    };

    let stem = sanitize_save_png_filename(default_name);
    let filters = vec![("Hình ảnh PNG (*.png)".to_string(), "*.png".to_string())];
    let chosen = match run_com_file_dialog_sta(
        true,
        "Lưu hình ảnh từ LVZ".to_string(),
        filters,
        Some(stem.clone()),
        Some("png".to_string()),
    ) {
        ComDialogOutcome::Selected(path) => Some(path),
        ComDialogOutcome::Cancelled => None,
        ComDialogOutcome::ComUnavailable => legacy_save_png_dialog(&stem)?,
    };

    let Some(path) = chosen else {
        return Ok(None);
    };
    let rgba_img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "Dữ liệu RGBA ảnh không hợp lệ.".to_string())?;
    image::DynamicImage::ImageRgba8(rgba_img)
        .save_with_format(&path, ImageFormat::Png)
        .map_err(|e| format!("Lưu tệp PNG thất bại: {e}"))?;
    Ok(Some(path))
}

fn extract_safe_dialog_ext(filename: &str) -> Option<String> {
    let dot_idx = filename.rfind('.')?;
    if dot_idx == 0 {
        return None;
    }
    let ext = filename[dot_idx + 1..].trim();
    if ext.is_empty()
        || ext.len() > 20
        || !ext
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

fn build_save_dialog_filters(ext_opt: Option<&str>) -> Vec<(String, String)> {
    if let Some(ext) = ext_opt {
        vec![
            (format!("Tệp *.{ext}"), format!("*.{ext}")),
            ("Tất cả tệp (*.*)".to_string(), "*.*".to_string()),
        ]
    } else {
        vec![("Tất cả tệp (*.*)".to_string(), "*.*".to_string())]
    }
}

fn pick_save_file_dialog_inner(
    title: &str,
    default_name: &str,
    empty_fallback: &str,
) -> Result<Option<PathBuf>, String> {
    let Some(_flight) = DialogFlightGuard::try_acquire() else {
        return Ok(None);
    };
    let clean_name = sanitize_windows_filename(default_name);
    let base_name = if clean_name.is_empty() {
        empty_fallback.to_string()
    } else {
        clean_name
    };
    let ext_opt = extract_safe_dialog_ext(&base_name);
    let filters = build_save_dialog_filters(ext_opt.as_deref());
    let legacy_pairs: Vec<(&str, &str)> = filters
        .iter()
        .map(|(l, p)| (l.as_str(), p.as_str()))
        .collect();
    match run_com_file_dialog_sta(
        true,
        title.to_string(),
        filters.clone(),
        Some(base_name.clone()),
        ext_opt.clone(),
    ) {
        ComDialogOutcome::Selected(path) => Ok(Some(path)),
        ComDialogOutcome::Cancelled => Ok(None),
        ComDialogOutcome::ComUnavailable => {
            legacy_save_file_dialog(title, &base_name, ext_opt.as_deref(), &legacy_pairs)
        }
    }
}

pub fn pick_save_download_path(default_name: &str, title: &str) -> Result<Option<PathBuf>, String> {
    let effective_title = if title.trim().is_empty() {
        "Lưu tệp đính kèm từ LVZ"
    } else {
        title.trim()
    };
    pick_save_file_dialog_inner(effective_title, default_name, "download")
}

pub fn save_file_copy_dialog(default_name: &str, src_path: &Path) -> Result<Option<PathBuf>, String> {
    if !src_path.is_file() {
        return Err(format!("Không tìm thấy tệp nguồn: {}", src_path.display()));
    }
    let Some(dst) = pick_save_file_dialog_inner(
        "Lưu tệp từ Trợ lý AI LVZ",
        default_name,
        "lvz_output",
    )? else {
        return Ok(None);
    };
    std::fs::copy(src_path, &dst).map_err(|e| format!("Lưu tệp thất bại: {e}"))?;
    Ok(Some(dst))
}

/// Moves `src` to `dst` atomically via Win32 `MoveFileExW` (same-volume write-through replace,
/// falling back to `MOVEFILE_COPY_ALLOWED` across drives/volumes).
pub fn move_downloaded_file(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("Không tìm thấy tệp tải về: {}", src.display()));
    }
    if src == dst {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Không tạo được thư mục đích: {e}"))?;
        }
    }
    let src_w = path_to_wide_null(src);
    let dst_w = path_to_wide_null(dst);
    let ok_same = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok_same != 0 {
        return Ok(());
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_NOT_SAME_DEVICE {
        let ok_cross = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED,
            )
        };
        if ok_cross != 0 {
            return Ok(());
        }
    }
    Err(format!(
        "Không thể lưu tệp tới đích ({}): {}",
        dst.display(),
        std::io::Error::last_os_error()
    ))
}

fn clean_abs_windows_path(path: &Path) -> Result<PathBuf, String> {
    let abs = std::path::absolute(path)
        .map_err(|e| format!("Đường dẫn tệp không hợp lệ: {e}"))?;
    let s = abs.to_string_lossy();
    let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
    Ok(PathBuf::from(stripped))
}

fn run_shell_execute_sta(
    op: &str,
    file: PathBuf,
    params: Option<String>,
    dir: Option<PathBuf>,
) -> Result<(), String> {
    let op_s = op.to_string();
    let exec = move || -> Result<(), String> {
        let op_w = to_wide_null(&op_s);
        let file_w = path_to_wide_null(&file);
        let params_w = params.as_deref().map(to_wide_null);
        let dir_w = dir.as_deref().map(path_to_wide_null);
        let rc = unsafe {
            ShellExecuteW(
                null_mut(),
                op_w.as_ptr(),
                file_w.as_ptr(),
                params_w.as_ref().map_or(null(), |v| v.as_ptr()),
                dir_w.as_ref().map_or(null(), |v| v.as_ptr()),
                SW_SHOWNORMAL,
            )
        };
        if rc > 32 {
            Ok(())
        } else {
            Err(format!("Không thể mở bằng Windows Shell (mã {rc})."))
        }
    };

    unsafe {
        let hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        if hr == S_OK || hr == S_FALSE {
            let _guard = ComStaGuard;
            return exec();
        }
        if hr == RPC_E_CHANGED_MODE {
            return std::thread::spawn(move || {
                let sub_hr = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
                if sub_hr != S_OK && sub_hr != S_FALSE {
                    return Err("Không khởi tạo được COM STA cho Windows Shell.".to_string());
                }
                let _guard = ComStaGuard;
                exec()
            })
            .join()
            .unwrap_or_else(|_| Err("Luồng mở tệp gặp lỗi.".to_string()));
        }
    }
    exec()
}

pub fn open_local_file_with_shell(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err(format!("Không tìm thấy tệp để mở: {}", path.display()));
    }
    let clean = clean_abs_windows_path(path)?;
    let dir = clean
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf);
    run_shell_execute_sta("open", clean, None, dir)
}

fn build_explorer_select_target(path: &Path) -> Result<(PathBuf, String), String> {
    let explorer_exe = std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("explorer.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("explorer.exe"));
    let clean = clean_abs_windows_path(path)?;
    let clean_str = clean.to_string_lossy();
    if clean_str.contains('\0') || clean_str.contains('"') {
        return Err("Đường dẫn tệp chứa ký tự không hợp lệ.".to_string());
    }
    if clean.exists() {
        return Ok((explorer_exe, format!("/select,\"{clean_str}\"")));
    }
    if let Some(parent) = clean.parent().filter(|p| p.is_dir()) {
        let p_str = parent.to_string_lossy();
        if !p_str.contains('\0') && !p_str.contains('"') {
            return Ok((explorer_exe, format!("\"{p_str}\"")));
        }
    }
    Err(format!("Không tìm thấy tệp hoặc thư mục: {}", path.display()))
}

pub fn reveal_file_in_explorer(path: &Path) -> Result<(), String> {
    let (explorer_exe, params) = build_explorer_select_target(path)?;
    run_shell_execute_sta("open", explorer_exe, Some(params), None)
}

pub fn pick_ai_document_or_image_file() -> Option<PathBuf> {
    pick_file_dialog(
        "Chọn tài liệu, PDF hoặc hình ảnh cho AI",
        &[
            (
                "Tài liệu & Ảnh (*.pdf;*.docx;*.xlsx;*.pptx;*.txt;*.md;*.csv;*.json;*.png;*.jpg)",
                "*.pdf;*.docx;*.xlsx;*.pptx;*.txt;*.md;*.csv;*.json;*.png;*.jpg;*.jpeg;*.webp",
            ),
            ("Tất cả tệp (*.*)", "*.*"),
        ],
    )
}

pub fn pick_ai_addon_exe_file() -> Option<PathBuf> {
    pick_file_dialog(
        "Chọn tệp gói mở rộng LVZ-AI.exe",
        &[("LVZ AI Addon (LVZ-AI*.exe)", "LVZ-AI*.exe;*.exe")],
    )
}

/// Encrypts `plain` bytes scoped to the current Windows user via Win32 DPAPI (`CryptProtectData`).
#[allow(dead_code)]
pub fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let cb_data = u32::try_from(plain.len()).map_err(|_| "Dữ liệu DPAPI quá lớn.".to_string())?;
    // Win32 CryptProtectData rejects pbData == NULL with ERROR_INVALID_PARAMETER (87) even when cbData == 0.
    let mut empty_sentinel = 0u8;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: if plain.is_empty() {
            &mut empty_sentinel as *mut u8
        } else {
            plain.as_ptr() as *mut u8
        },
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    unsafe {
        let ok = CryptProtectData(
            &in_blob,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        );
        if ok == 0 {
            let err = GetLastError();
            return Err(format!("CryptProtectData thất bại (Win32 error {err})"));
        }
        let result = if out_blob.cbData == 0 {
            Ok(Vec::new())
        } else if out_blob.pbData.is_null() {
            Err("CryptProtectData trả về con trỏ dữ liệu rỗng.".to_string())
        } else {
            Ok(std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec())
        };
        if !out_blob.pbData.is_null() {
            LocalFree(out_blob.pbData as HLOCAL);
        }
        result
    }
}

/// Decrypts a Win32 DPAPI blob previously created by `dpapi_protect` for the current Windows user.
#[allow(dead_code)]
pub fn dpapi_unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
    let cb_data = u32::try_from(blob.len()).map_err(|_| "Dữ liệu DPAPI quá lớn.".to_string())?;
    if cb_data == 0 {
        return Err("Dữ liệu DPAPI rỗng.".to_string());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: cb_data,
        pbData: blob.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: null_mut(),
    };
    unsafe {
        let ok = CryptUnprotectData(
            &in_blob,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        );
        if ok == 0 {
            let err = GetLastError();
            return Err(format!("CryptUnprotectData thất bại (Win32 error {err})"));
        }
        let result = if out_blob.cbData == 0 {
            Ok(Vec::new())
        } else if out_blob.pbData.is_null() {
            Err("CryptUnprotectData trả về con trỏ dữ liệu rỗng.".to_string())
        } else {
            Ok(std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec())
        };
        if !out_blob.pbData.is_null() {
            if out_blob.cbData > 0 {
                std::ptr::write_bytes(out_blob.pbData, 0, out_blob.cbData as usize);
            }
            LocalFree(out_blob.pbData as HLOCAL);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_explorer_select_target, build_legacy_filter_utf16, build_save_dialog_filters,
        dpapi_protect, dpapi_unprotect, extract_safe_dialog_ext, is_tray_activate_event,
        is_tray_context_menu_event, move_downloaded_file, profile_mutex_name,
        sanitize_filter_pairs, sanitize_save_png_filename, sanitize_windows_filename, utf16_fixed,
        window_title_matches_profile, CallJobObject, DialogFlightGuard, ProfileInstanceGuard,
        TrayAction, TrayWindowState, MAX_TRAY_ACTIONS, NIN_KEYSELECT_VAL,
    };
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;
    use windows_sys::Win32::UI::Shell::{NIN_BALLOONUSERCLICK, NIN_SELECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP,
    };

    #[test]
    fn dpapi_round_trip_and_tamper_rejection() {
        let secret = b"synthetic-test-session-token-v0.9.0-!@#$%";
        let protected = dpapi_protect(secret).expect("dpapi_protect should succeed");
        assert!(!protected.is_empty());
        assert_ne!(protected.as_slice(), secret);

        let recovered = dpapi_unprotect(&protected).expect("dpapi_unprotect should succeed");
        assert_eq!(recovered.as_slice(), secret);

        // Empty plaintext round-trip
        let empty_blob = dpapi_protect(&[]).expect("dpapi_protect empty should succeed");
        assert!(!empty_blob.is_empty());
        let empty_out = dpapi_unprotect(&empty_blob).expect("dpapi_unprotect empty should succeed");
        assert!(empty_out.is_empty());

        // Corrupted / empty blobs must fail
        assert!(dpapi_unprotect(&[]).is_err());
        let mut tampered = protected.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(dpapi_unprotect(&tampered).is_err());
    }

    #[test]
    fn utf16_fixed_never_splits_surrogate_pair() {
        // Emoji requires 2 UTF-16 code units; at idx 3 in an N=5 buffer, only 1 unit fits before NUL,
        // so it must not leave an unpaired high surrogate at buf[3].
        let mut buf = [0u16; 5];
        utf16_fixed("abc🚀z", &mut buf);
        assert_eq!(buf[..3], [b'a' as u16, b'b' as u16, b'c' as u16]);
        assert_eq!(buf[3], 0);
        assert_eq!(buf[4], 0);
        assert!(
            !(0xD800..=0xDBFF).contains(&buf[3]),
            "must never write an unpaired high surrogate"
        );

        let mut wide = [0u16; 16];
        utf16_fixed("Chào 🚀!", &mut wide);
        let nul_pos = wide.iter().position(|&c| c == 0).unwrap();
        let decoded = String::from_utf16(&wide[..nul_pos]).expect("valid UTF-16");
        assert_eq!(decoded, "Chào 🚀!");
    }

    #[test]
    fn profile_instance_guard_double_acquire_returns_none() {
        let test_profile = format!("utest_mutex_{}", std::process::id());
        assert_eq!(
            profile_mutex_name(None),
            "Local\\LVZ_Profile_default"
        );
        assert_eq!(
            profile_mutex_name(Some("DEFAULT")),
            "Local\\LVZ_Profile_default"
        );
        assert_eq!(
            profile_mutex_name(Some("Acc2")),
            "Local\\LVZ_Profile_acc2"
        );

        let first = ProfileInstanceGuard::acquire(Some(&test_profile))
            .expect("first mutex acquire must succeed");
        assert!(first.is_some(), "first acquire must own the profile mutex");

        // Second acquire (even with different case) must see ERROR_ALREADY_EXISTS -> Ok(None)
        let second = ProfileInstanceGuard::acquire(Some(&test_profile.to_ascii_uppercase()))
            .expect("second mutex acquire must not error");
        assert!(
            second.is_none(),
            "duplicate acquire for same canonical profile must return None"
        );

        // Dropping first guard releases the named mutex handle so a fresh acquire succeeds again
        drop(first);
        let third = ProfileInstanceGuard::acquire(Some(&test_profile))
            .expect("re-acquire after drop must succeed");
        assert!(
            third.is_some(),
            "re-acquire after guard drop must obtain ownership again"
        );
    }

    #[test]
    fn window_title_matching_distinguishes_profiles() {
        assert!(window_title_matches_profile("LVZ", None));
        assert!(window_title_matches_profile("LVZ — Alice", None));
        assert!(window_title_matches_profile("(12) LVZ — Alice", None));
        assert!(window_title_matches_profile("(3) LVZ", Some("default")));
        assert!(!window_title_matches_profile("LVZ [acc2]", None));
        assert!(!window_title_matches_profile("LVZ [acc2] — Bob", None));

        assert!(window_title_matches_profile("LVZ [acc2]", Some("acc2")));
        assert!(window_title_matches_profile("LVZ [Acc2] — Bob", Some("ACC2")));
        assert!(window_title_matches_profile("(4) LVZ [acc2] — Bob", Some("acc2")));
        assert!(!window_title_matches_profile("LVZ [acc20]", Some("acc2")));
        assert!(!window_title_matches_profile("LVZ — Alice", Some("acc2")));
    }

    #[test]
    fn filename_and_filter_sanitization_edge_cases() {
        // Empty or blank-pattern filters must produce None (so lpstrFilter receives NULL, never single-NUL OOB)
        assert!(build_legacy_filter_utf16(&[]).is_none());
        assert!(build_legacy_filter_utf16(&[("Empty", "   ")]).is_none());

        // Embedded NULs must be stripped so filter pairs stay structurally intact and double-NUL terminated
        let cleaned = sanitize_filter_pairs(&[("Images\0Injected", "*.png\0*.exe")]);
        assert_eq!(cleaned, vec![("ImagesInjected".to_string(), "*.png*.exe".to_string())]);
        let wide = build_legacy_filter_utf16(&[("PNG\0File", "*.png\0")]).expect("non-empty filter");
        assert!(wide.len() >= 4);
        assert_eq!(&wide[wide.len() - 2..], &[0, 0]);
        // Exactly 3 NULs: after label, after pattern, and final list terminator
        assert_eq!(wide.iter().filter(|&&u| u == 0).count(), 3);

        // Save PNG filename sanitization: control chars, forbidden chars, reserved DOS device names, fallbacks
        assert_eq!(sanitize_save_png_filename("CON"), "_CON.png");
        assert_eq!(sanitize_save_png_filename("con.png"), "_con.png");
        assert_eq!(sanitize_save_png_filename("lpt1... "), "_lpt1.png");
        assert_eq!(
            sanitize_save_png_filename("a\x00\x01/b:c*?.png"),
            "abc.png"
        );
        assert_eq!(sanitize_save_png_filename(".."), "lvz-image.png");
        assert_eq!(sanitize_save_png_filename("   "), "lvz-image.png");
        assert_eq!(sanitize_save_png_filename("???***"), "lvz-image.png");
        assert_eq!(sanitize_save_png_filename("photo.PNG"), "photo.PNG");
        assert_eq!(sanitize_save_png_filename("Ảnh chụp 🚀"), "Ảnh chụp 🚀.png");
    }

    #[test]
    fn dialog_flight_guard_blocks_concurrent_reentry() {
        let g1 = DialogFlightGuard::try_acquire().expect("first flight guard must acquire");
        assert!(
            DialogFlightGuard::try_acquire().is_none(),
            "concurrent dialog entry must be rejected while one is in flight"
        );
        drop(g1);
        let g2 = DialogFlightGuard::try_acquire().expect("flight guard must release on drop");
        drop(g2);
    }

    #[test]
    fn call_job_object_creates_assigns_and_kills_child_on_drop() {
        use std::os::windows::io::AsRawHandle;
        use std::process::{Command, Stdio};

        let job = CallJobObject::new_kill_on_close().expect("CallJobObject creation must succeed");
        // Reject null process handle safely.
        assert!(job.assign_process_raw(std::ptr::null_mut()).is_err());

        // Spawn a lightweight System32 child blocking on piped stdin and attach to Job Object.
        let mut child = Command::new("sort.exe")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sort.exe");
        let raw_handle = child.as_raw_handle();
        let assign_res = job.assign_process_raw(raw_handle);
        assert!(
            assign_res.is_ok(),
            "assign_process_raw should succeed: {:?}",
            assign_res
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "child should still be running while job handle is open"
        );

        // Dropping the Job Object handle must terminate the assigned child even while stdin is open.
        drop(job);
        let mut exited = false;
        for _ in 0..40 {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(exited, "child process must terminate when CallJobObject drops");
    }

    #[test]
    fn windows_filename_and_save_dialog_filters_preserve_exact_extensions() {
        assert_eq!(
            sanitize_windows_filename("Báo cáo tài chính Q4 (bản cuối).xlsx"),
            "Báo cáo tài chính Q4 (bản cuối).xlsx"
        );
        assert_eq!(sanitize_windows_filename("../../secret/report.pdf"), "report.pdf");
        assert_eq!(sanitize_windows_filename(r"C:\fakepath\a:b*c?.docx"), "abc.docx");
        assert_eq!(sanitize_windows_filename("CON.pdf"), "_CON.pdf");
        assert_eq!(sanitize_windows_filename("Makefile"), "Makefile");
        assert_eq!(sanitize_windows_filename("..."), "");

        let long_stem = "a".repeat(220);
        let long_sanitized = sanitize_windows_filename(&format!("{long_stem}.pptx"));
        assert!(long_sanitized.ends_with(".pptx"), "got {long_sanitized}");
        assert!(long_sanitized.chars().count() <= 180);

        // Extensionless filenames MUST NOT default to .txt!
        assert_eq!(extract_safe_dialog_ext("Makefile"), None);
        assert_eq!(extract_safe_dialog_ext(".gitignore"), None);
        assert_eq!(
            build_save_dialog_filters(None),
            vec![("Tất cả tệp (*.*)".to_string(), "*.*".to_string())]
        );
        assert_eq!(extract_safe_dialog_ext("report.PDF").as_deref(), Some("pdf"));
        assert_eq!(
            build_save_dialog_filters(Some("pdf")),
            vec![
                ("Tệp *.pdf".to_string(), "*.pdf".to_string()),
                ("Tất cả tệp (*.*)".to_string(), "*.*".to_string()),
            ]
        );
    }

    #[test]
    fn move_downloaded_file_and_explorer_select_args_work() {
        let tmp = std::env::temp_dir().join(format!("lvz_win_dl_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let src = tmp.join("payload.bin.part");
        let dst = tmp.join("sub").join("Tài liệu gốc.bin");
        std::fs::write(&src, b"\x00\x01\x02hello-bytes\xff").unwrap();

        move_downloaded_file(&src, &dst).expect("move_downloaded_file should succeed");
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"\x00\x01\x02hello-bytes\xff");

        let (exe, params) = build_explorer_select_target(&dst).expect("explorer target");
        assert!(exe.to_string_lossy().to_ascii_lowercase().ends_with("explorer.exe"));
        assert!(params.starts_with("/select,\""), "got {params}");
        assert!(params.contains("Tài liệu gốc.bin"), "got {params}");
        assert!(!params.contains(r"\\?\"), "must strip UNC verbatim prefix: {params}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tray_events_and_action_queue_behave_correctly() {
        assert!(is_tray_activate_event(WM_LBUTTONUP));
        assert!(is_tray_activate_event(WM_LBUTTONDBLCLK));
        assert!(is_tray_activate_event(NIN_BALLOONUSERCLICK));
        assert!(is_tray_activate_event(NIN_SELECT));
        assert!(is_tray_activate_event(NIN_KEYSELECT_VAL));
        assert!(!is_tray_activate_event(WM_RBUTTONUP));

        assert!(is_tray_context_menu_event(WM_RBUTTONUP));
        assert!(is_tray_context_menu_event(WM_CONTEXTMENU));
        assert!(!is_tray_context_menu_event(WM_LBUTTONUP));

        let state = TrayWindowState {
            tray_added: AtomicBool::new(true),
            notifications_enabled: AtomicBool::new(true),
            hicon_raw: 0,
            taskbar_created_msg: 0,
            tip_utf16: [0; 128],
            pending_actions: Mutex::new(VecDeque::new()),
        };
        for _ in 0..20 {
            state.push_action(TrayAction::ToggleNotifications);
        }
        state.push_action(TrayAction::OpenNotificationSettings);
        let drained = state.drain_actions();
        assert_eq!(drained.len(), MAX_TRAY_ACTIONS);
        assert_eq!(drained.last().copied(), Some(TrayAction::OpenNotificationSettings));
        assert!(state.drain_actions().is_empty());
    }
}
