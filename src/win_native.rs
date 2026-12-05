//! Native Windows OS integrations with zero Electron/Chromium/child-process overhead:
//! - System tray + native Windows Toast/Balloon notifications (`Shell_NotifyIconW`)
//! - Sound alert (`MessageBeep`) + Taskbar highlight (`FlashWindowEx`)
//! - Native file pickers (`GetOpenFileNameW`)
//! - Clipboard screenshot / image paste (`arboard` -> PNG)

use image::{ImageFormat, RgbaImage};
use std::io::Cursor;
use std::path::PathBuf;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, FlashWindowEx,
    GetWindowThreadProcessId, HWND_MESSAGE, IDI_APPLICATION, IsWindowVisible, LoadIconW,
    RegisterClassW, FLASHWINFO, FLASHW_TIMERNOFG, FLASHW_TRAY, WNDCLASSW,
};

#[link(name = "user32")]
extern "system" {
    fn MessageBeep(uType: u32) -> i32;
}

const TRAY_ICON_ID: u32 = 1001;

fn utf16_fixed<const N: usize>(s: &str, out: &mut [u16; N]) {
    out.fill(0);
    let mut idx = 0;
    for ch in s.encode_utf16() {
        if idx + 1 >= N {
            break;
        }
        out[idx] = ch;
        idx += 1;
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub struct WinNotifier {
    hwnd: HWND,
    tray_added: bool,
    hicon: *mut core::ffi::c_void,
    tip_label: String,
}

unsafe impl Send for WinNotifier {}

impl WinNotifier {
    pub fn new() -> Self {
        let tip_label = match crate::storage::Storage::active_profile() {
            Some(p) => format!("LVZ [{p}]"),
            None => "LVZ".to_string(),
        };
        unsafe {
            let hinst = GetModuleHandleW(null_mut());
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

            let hwnd = CreateWindowExW(
                0,
                cls_name.as_ptr(),
                cls_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinst,
                null_mut(),
            );
            let mut hicon = LoadIconW(hinst, 1usize as *const u16);
            if hicon.is_null() {
                hicon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            let mut notifier = Self {
                hwnd,
                tray_added: false,
                hicon,
                tip_label,
            };
            notifier.ensure_tray_icon();
            notifier
        }
    }

    fn ensure_tray_icon(&mut self) {
        if self.hwnd.is_null() || self.tray_added {
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_ICON | NIF_TIP;
            nid.hIcon = self.hicon;
            utf16_fixed(&self.tip_label, &mut nid.szTip);
            if Shell_NotifyIconW(NIM_ADD, &nid) != 0 {
                self.tray_added = true;
            }
        }
    }

    pub fn notify(&mut self, title: &str, body: &str, play_sound: bool) {
        self.ensure_tray_icon();
        if self.hwnd.is_null() || !self.tray_added {
            if play_sound {
                unsafe {
                    MessageBeep(0x00000040);
                }
            }
            flash_app_window();
            return;
        }
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_ICON_ID;
            nid.uFlags = NIF_INFO | NIF_TIP | NIF_ICON;
            nid.hIcon = self.hicon;
            nid.dwInfoFlags = NIIF_INFO;
            utf16_fixed(&self.tip_label, &mut nid.szTip);
            utf16_fixed(title, &mut nid.szInfoTitle);
            utf16_fixed(body, &mut nid.szInfo);
            Shell_NotifyIconW(NIM_MODIFY, &nid);
            if play_sound {
                MessageBeep(0x00000040);
            }
        }
        flash_app_window();
    }
}

impl Drop for WinNotifier {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                if self.tray_added {
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = self.hwnd;
                    nid.uID = TRAY_ICON_ID;
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                }
                DestroyWindow(self.hwnd);
            }
        }
    }
}

struct FindHwndCtx {
    pid: u32,
    found: HWND,
}

unsafe extern "system" fn enum_find_self_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam as *mut FindHwndCtx);
    let mut win_pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut win_pid);
    if win_pid == ctx.pid && IsWindowVisible(hwnd) != 0 {
        ctx.found = hwnd;
        return 0;
    }
    1
}

pub fn flash_app_window() {
    unsafe {
        let mut ctx = FindHwndCtx {
            pid: GetCurrentProcessId(),
            found: null_mut(),
        };
        EnumWindows(
            Some(enum_find_self_window),
            &mut ctx as *mut FindHwndCtx as LPARAM,
        );
        if !ctx.found.is_null() {
            let fwi = FLASHWINFO {
                cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                hwnd: ctx.found,
                dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
                uCount: 4,
                dwTimeout: 0,
            };
            FlashWindowEx(&fwi);
        }
    }
}

pub fn pick_file_dialog(title: &str, filter_pairs: &[(&str, &str)]) -> Option<PathBuf> {
    let mut filter_utf16: Vec<u16> = Vec::new();
    for (label, pat) in filter_pairs {
        filter_utf16.extend(label.encode_utf16());
        filter_utf16.push(0);
        filter_utf16.extend(pat.encode_utf16());
        filter_utf16.push(0);
    }
    filter_utf16.push(0);

    let title_w = to_wide_null(title);
    let mut file_buf = vec![0u16; 2048];

    unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = null_mut();
        ofn.lpstrFilter = filter_utf16.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

        if GetOpenFileNameW(&mut ofn) != 0 {
            let end = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
            if end > 0 {
                let path_str = String::from_utf16_lossy(&file_buf[..end]);
                return Some(PathBuf::from(path_str));
            }
        }
    }
    None
}

pub fn pick_photo_file() -> Option<PathBuf> {
    pick_file_dialog(
        "Chọn hình ảnh để gửi qua LVZ",
        &[
            ("Hình ảnh (*.png;*.jpg;*.jpeg;*.webp;*.gif)", "*.png;*.jpg;*.jpeg;*.webp;*.gif"),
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
