//! Native Windows OS integrations with zero Electron/Chromium/child-process overhead:
//! - System tray + native Windows Toast/Balloon notifications (`Shell_NotifyIconW`)
//! - Sound alert (`MessageBeep`) + Taskbar highlight (`FlashWindowEx`)
//! - Native file pickers (`GetOpenFileNameW`)
//! - Clipboard screenshot / image paste (`arboard` -> PNG)

use image::{ImageFormat, RgbaImage};
use std::io::Cursor;
use std::path::PathBuf;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, BOOL, HLOCAL, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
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
    if N <= 1 {
        return;
    }
    let mut idx = 0usize;
    for ch in s.chars() {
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
    creator_tid: u32,
}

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
            let mut hicon = LoadIconW(hinst, std::ptr::without_provenance::<u16>(1));
            if hicon.is_null() {
                hicon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            let mut notifier = Self {
                hwnd,
                tray_added: false,
                hicon,
                tip_label,
                creator_tid: GetCurrentThreadId(),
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
                if GetCurrentThreadId() == self.creator_tid {
                    DestroyWindow(self.hwnd);
                }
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

pub fn find_self_window_hwnd() -> HWND {
    unsafe {
        let mut ctx = FindHwndCtx {
            pid: GetCurrentProcessId(),
            found: null_mut(),
        };
        EnumWindows(
            Some(enum_find_self_window),
            &mut ctx as *mut FindHwndCtx as LPARAM,
        );
        ctx.found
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
    let mut file_buf = vec![0u16; 4096];

    unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = find_self_window_hwnd();
        ofn.lpstrFilter = filter_utf16.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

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
    let rgba_img = RgbaImage::from_raw(width, height, rgba.to_vec())
        .ok_or_else(|| "Dữ liệu RGBA ảnh không hợp lệ.".to_string())?;

    let mut filter_utf16: Vec<u16> = Vec::new();
    for part in ["Hình ảnh PNG (*.png)", "*.png"] {
        filter_utf16.extend(part.encode_utf16());
        filter_utf16.push(0);
    }
    filter_utf16.push(0);

    let sanitized: String = default_name
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let stem = if sanitized.trim().is_empty() {
        "lvz-image.png".to_string()
    } else if sanitized.to_ascii_lowercase().ends_with(".png") {
        sanitized
    } else {
        format!("{sanitized}.png")
    };

    let mut file_buf = vec![0u16; 2048];
    for (dst, u) in file_buf.iter_mut().take(2040).zip(stem.encode_utf16()) {
        *dst = u;
    }

    let title_w = to_wide_null("Lưu hình ảnh từ LVZ");
    let def_ext_w = to_wide_null("png");
    let chosen: Option<PathBuf> = unsafe {
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = find_self_window_hwnd();
        ofn.lpstrFilter = filter_utf16.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.lpstrDefExt = def_ext_w.as_ptr();
        ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

        if GetSaveFileNameW(&mut ofn) != 0 {
            let end = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
            if end > 0 {
                Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
            } else {
                None
            }
        } else {
            None
        }
    };

    let Some(path) = chosen else {
        return Ok(None);
    };
    image::DynamicImage::ImageRgba8(rgba_img)
        .save_with_format(&path, ImageFormat::Png)
        .map_err(|e| format!("Lưu tệp PNG thất bại: {e}"))?;
    Ok(Some(path))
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
    use super::{dpapi_protect, dpapi_unprotect, utf16_fixed};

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
}
