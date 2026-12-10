//! Native Windows 10/11 Direct2D + DirectWrite (`COLOR_FONT`) + WIC color emoji renderer,
//! rich text tokenizer (URLs, Unicode emoji clusters, Zalo classic shortcodes),
//! CJK/Hangul detection, and categorized emoji catalog.

use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::null_mut;

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D2D1PixelFormat {
    format: u32,
    alpha_mode: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D2D1RenderTargetProperties {
    rtype: u32,
    pixel_format: D2D1PixelFormat,
    dpi_x: f32,
    dpi_y: f32,
    usage: u32,
    min_level: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D2D1ColorF {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct D2D1RectF {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

// Verified from Windows SDK 10.0.26100.0 headers (`wincodec.h`, `d2d1.h`, `dwrite.h`, `dxgiformat.h`, `dcommon.h`).
const CLSID_WIC_IMAGING_FACTORY: Guid = Guid {
    data1: 0xcacaf262,
    data2: 0x9370,
    data3: 0x4615,
    data4: [0xa1, 0x3b, 0x9f, 0x55, 0x39, 0xda, 0x4c, 0x0a],
};
const IID_IWIC_IMAGING_FACTORY: Guid = Guid {
    data1: 0xec5ec8a9,
    data2: 0xc395,
    data3: 0x4314,
    data4: [0x9c, 0x77, 0x54, 0xd7, 0xa9, 0x35, 0xff, 0x70],
};
const GUID_WIC_PIXEL_FORMAT_32BPP_PBGRA: Guid = Guid {
    data1: 0x6fddc324,
    data2: 0x4e03,
    data3: 0x4bfe,
    data4: [0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x10],
};
const IID_ID2D1_FACTORY: Guid = Guid {
    data1: 0x06152247,
    data2: 0x6f50,
    data3: 0x465a,
    data4: [0x92, 0x45, 0x11, 0x8b, 0xfd, 0x3b, 0x60, 0x07],
};
const IID_IDWRITE_FACTORY: Guid = Guid {
    data1: 0xb859ee5a,
    data2: 0xd838,
    data3: 0x4b5b,
    data4: [0xa2, 0xe8, 0x1a, 0xdc, 0x7d, 0x93, 0xdb, 0x48],
};

const COINIT_APARTMENTTHREADED: u32 = 0x2;
const CLSCTX_INPROC_SERVER: u32 = 0x1;
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106u32 as i32;
const WIC_BITMAP_CACHE_ON_LOAD: u32 = 0x2;
const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
const D2D1_ALPHA_MODE_PREMULTIPLIED: u32 = 1;
const D2D1_FACTORY_TYPE_SINGLE_THREADED: u32 = 0;
const D2D1_DRAW_TEXT_OPTIONS_CLIP: u32 = 0x0000_0002;
const D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT: u32 = 0x0000_0004;
// Verified from Windows SDK 10.0.26100.0 `winerror.h` line 59599.
const D2DERR_RECREATE_TARGET: i32 = 0x8899_000Cu32 as i32;
const DWRITE_FACTORY_TYPE_SHARED: u32 = 0;
const DWRITE_FONT_WEIGHT_NORMAL: u32 = 400;
const DWRITE_FONT_STYLE_NORMAL: u32 = 0;
const DWRITE_FONT_STRETCH_NORMAL: u32 = 5;
const DWRITE_TEXT_ALIGNMENT_CENTER: u32 = 2;
const DWRITE_PARAGRAPH_ALIGNMENT_CENTER: u32 = 2;
// Verified from Windows SDK 10.0.26100.0 `dwrite.h` line 1812 (`IDWriteTextFormat::SetWordWrapping`, slot 5).
const DWRITE_WORD_WRAPPING_NO_WRAP: u32 = 1;

const MAX_EMOJI_CLUSTER_CODEPOINTS: usize = 16;
const MAX_EMOJI_CLUSTER_ZWJ_JOINS: usize = 8;
const MAX_NEGATIVE_CACHE: usize = 512;

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pv_reserved: *mut c_void, dw_coinit: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const Guid,
        punk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "d2d1")]
extern "system" {
    fn D2D1CreateFactory(
        factory_type: u32,
        riid: *const Guid,
        p_factory_options: *const c_void,
        pp_i_factory: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "dwrite")]
extern "system" {
    fn DWriteCreateFactory(
        factory_type: u32,
        iid: *const Guid,
        factory: *mut *mut c_void,
    ) -> i32;
}

#[inline]
unsafe fn com_slot(obj: *mut c_void, idx: usize) -> *const c_void {
    let vtbl = *(obj as *const *const *const c_void);
    *vtbl.add(idx)
}

#[inline]
unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let f: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(com_slot(obj, 2));
        let _ = f(obj);
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Reusable Windows 10/11 Direct2D + DirectWrite (`ENABLE_COLOR_FONT`) + WIC color emoji rasterizer.
pub struct ColorEmojiRenderer {
    size: u32,
    com_owned: bool,
    wic_factory: *mut c_void,
    wic_bitmap: *mut c_void,
    d2d_factory: *mut c_void,
    d2d_rt: *mut c_void,
    brush: *mut c_void,
    dwrite_factory: *mut c_void,
    text_format: *mut c_void,
    scratch_bgra: Vec<u8>,
    failed_cache: HashSet<String>,
    failed_order: VecDeque<String>,
}

impl Drop for ColorEmojiRenderer {
    fn drop(&mut self) {
        unsafe {
            com_release(self.text_format);
            com_release(self.dwrite_factory);
            com_release(self.brush);
            com_release(self.d2d_rt);
            com_release(self.d2d_factory);
            com_release(self.wic_bitmap);
            com_release(self.wic_factory);
            if self.com_owned {
                CoUninitialize();
            }
        }
    }
}

impl ColorEmojiRenderer {
    pub fn new(size_px: u32) -> Option<Self> {
        let size = size_px.clamp(16, 128);
        let hr_com = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED) };
        let com_owned = if hr_com == 0 || hr_com == 1 {
            true
        } else if hr_com == RPC_E_CHANGED_MODE {
            false
        } else {
            return None;
        };

        let mut renderer = Self {
            size,
            com_owned,
            wic_factory: null_mut(),
            wic_bitmap: null_mut(),
            d2d_factory: null_mut(),
            d2d_rt: null_mut(),
            brush: null_mut(),
            dwrite_factory: null_mut(),
            text_format: null_mut(),
            scratch_bgra: vec![0u8; (size as usize) * (size as usize) * 4],
            failed_cache: HashSet::new(),
            failed_order: VecDeque::new(),
        };

        unsafe {
            let hr = CoCreateInstance(
                &CLSID_WIC_IMAGING_FACTORY,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_IWIC_IMAGING_FACTORY,
                &mut renderer.wic_factory,
            );
            if hr < 0 || renderer.wic_factory.is_null() {
                return None;
            }

            // IWICImagingFactory::CreateBitmap (slot 17)
            let create_bmp: unsafe extern "system" fn(
                *mut c_void,
                u32,
                u32,
                *const Guid,
                u32,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(com_slot(renderer.wic_factory, 17));
            let hr = create_bmp(
                renderer.wic_factory,
                size,
                size,
                &GUID_WIC_PIXEL_FORMAT_32BPP_PBGRA,
                WIC_BITMAP_CACHE_ON_LOAD,
                &mut renderer.wic_bitmap,
            );
            if hr < 0 || renderer.wic_bitmap.is_null() {
                return None;
            }

            let hr = D2D1CreateFactory(
                D2D1_FACTORY_TYPE_SINGLE_THREADED,
                &IID_ID2D1_FACTORY,
                null_mut(),
                &mut renderer.d2d_factory,
            );
            if hr < 0 || renderer.d2d_factory.is_null() {
                return None;
            }

            let (rt, brush) =
                Self::create_render_target_and_brush(renderer.d2d_factory, renderer.wic_bitmap)?;
            renderer.d2d_rt = rt;
            renderer.brush = brush;

            let hr = DWriteCreateFactory(
                DWRITE_FACTORY_TYPE_SHARED,
                &IID_IDWRITE_FACTORY,
                &mut renderer.dwrite_factory,
            );
            if hr < 0 || renderer.dwrite_factory.is_null() {
                return None;
            }

            let family = to_wide_null("Segoe UI Emoji");
            let locale = to_wide_null("en-US");
            // IDWriteFactory::CreateTextFormat (slot 15)
            let create_fmt: unsafe extern "system" fn(
                *mut c_void,
                *const u16,
                *mut c_void,
                u32,
                u32,
                u32,
                f32,
                *const u16,
                *mut *mut c_void,
            ) -> i32 = std::mem::transmute(com_slot(renderer.dwrite_factory, 15));
            let font_size = (size as f32) * 0.78;
            let hr = create_fmt(
                renderer.dwrite_factory,
                family.as_ptr(),
                null_mut(),
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size,
                locale.as_ptr(),
                &mut renderer.text_format,
            );
            if hr < 0 || renderer.text_format.is_null() {
                return None;
            }

            // IDWriteTextFormat::SetTextAlignment (slot 3), SetParagraphAlignment (slot 4),
            // SetWordWrapping (slot 5) — prevents wide fallback glyphs (e.g. "VN") from wrapping.
            let set_talign: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(com_slot(renderer.text_format, 3));
            let set_palign: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(com_slot(renderer.text_format, 4));
            let set_wrap: unsafe extern "system" fn(*mut c_void, u32) -> i32 =
                std::mem::transmute(com_slot(renderer.text_format, 5));
            let _ = set_talign(renderer.text_format, DWRITE_TEXT_ALIGNMENT_CENTER);
            let _ = set_palign(renderer.text_format, DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
            let _ = set_wrap(renderer.text_format, DWRITE_WORD_WRAPPING_NO_WRAP);
        }

        Some(renderer)
    }

    unsafe fn create_render_target_and_brush(
        d2d_factory: *mut c_void,
        wic_bitmap: *mut c_void,
    ) -> Option<(*mut c_void, *mut c_void)> {
        if d2d_factory.is_null() || wic_bitmap.is_null() {
            return None;
        }
        let rt_props = D2D1RenderTargetProperties {
            rtype: 0,
            pixel_format: D2D1PixelFormat {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alpha_mode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpi_x: 96.0,
            dpi_y: 96.0,
            usage: 0,
            min_level: 0,
        };
        // ID2D1Factory::CreateWicBitmapRenderTarget (slot 13)
        let mut d2d_rt: *mut c_void = null_mut();
        let create_rt: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            *const D2D1RenderTargetProperties,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(com_slot(d2d_factory, 13));
        let hr = create_rt(d2d_factory, wic_bitmap, &rt_props, &mut d2d_rt);
        if hr < 0 || d2d_rt.is_null() {
            return None;
        }

        let brush_color = D2D1ColorF {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        };
        // ID2D1RenderTarget::CreateSolidColorBrush (slot 8)
        let mut brush: *mut c_void = null_mut();
        let create_brush: unsafe extern "system" fn(
            *mut c_void,
            *const D2D1ColorF,
            *const c_void,
            *mut *mut c_void,
        ) -> i32 = std::mem::transmute(com_slot(d2d_rt, 8));
        let hr = create_brush(d2d_rt, &brush_color, null_mut(), &mut brush);
        if hr < 0 || brush.is_null() {
            com_release(d2d_rt);
            return None;
        }
        Some((d2d_rt, brush))
    }

    fn recreate_render_target(&mut self) -> bool {
        unsafe {
            let old_brush = std::mem::replace(&mut self.brush, null_mut());
            let old_rt = std::mem::replace(&mut self.d2d_rt, null_mut());
            com_release(old_brush);
            com_release(old_rt);
            if let Some((rt, brush)) =
                Self::create_render_target_and_brush(self.d2d_factory, self.wic_bitmap)
            {
                self.d2d_rt = rt;
                self.brush = brush;
                true
            } else {
                false
            }
        }
    }

    fn record_failed(&mut self, emoji: &str) {
        if self.failed_cache.insert(emoji.to_string()) {
            self.failed_order.push_back(emoji.to_string());
            while self.failed_order.len() > MAX_NEGATIVE_CACHE {
                if let Some(old) = self.failed_order.pop_front() {
                    self.failed_cache.remove(&old);
                }
            }
        }
    }

    unsafe fn draw_once(&self, utf16: &[u16], rect: &D2D1RectF, clear_color: &D2D1ColorF) -> i32 {
        let begin_draw: unsafe extern "system" fn(*mut c_void) =
            std::mem::transmute(com_slot(self.d2d_rt, 48));
        let clear_rt: unsafe extern "system" fn(*mut c_void, *const D2D1ColorF) =
            std::mem::transmute(com_slot(self.d2d_rt, 47));
        let draw_text: unsafe extern "system" fn(
            *mut c_void,
            *const u16,
            u32,
            *mut c_void,
            *const D2D1RectF,
            *mut c_void,
            u32,
            u32,
        ) = std::mem::transmute(com_slot(self.d2d_rt, 27));
        let end_draw: unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32 =
            std::mem::transmute(com_slot(self.d2d_rt, 49));

        begin_draw(self.d2d_rt);
        clear_rt(self.d2d_rt, clear_color);
        draw_text(
            self.d2d_rt,
            utf16.as_ptr(),
            utf16.len() as u32,
            self.text_format,
            rect,
            self.brush,
            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_CLIP,
            0,
        );
        end_draw(self.d2d_rt, null_mut(), null_mut())
    }

    pub fn render_rgba(&mut self, emoji: &str) -> Option<(usize, usize, Vec<u8>)> {
        if emoji.is_empty()
            || emoji.chars().count() > MAX_EMOJI_CLUSTER_CODEPOINTS
            || self.failed_cache.contains(emoji)
        {
            return None;
        }
        if (self.d2d_rt.is_null() || self.brush.is_null()) && !self.recreate_render_target() {
            return None;
        }
        let utf16: Vec<u16> = emoji.encode_utf16().collect();
        let size_f = self.size as f32;
        let rect = D2D1RectF {
            left: 0.0,
            top: 0.0,
            right: size_f,
            bottom: size_f,
        };
        let clear_color = D2D1ColorF {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };

        unsafe {
            let mut hr_end = self.draw_once(&utf16, &rect, &clear_color);
            if hr_end == D2DERR_RECREATE_TARGET {
                if !self.recreate_render_target() {
                    return None;
                }
                hr_end = self.draw_once(&utf16, &rect, &clear_color);
            }
            if hr_end < 0 {
                return None;
            }

            let copy_pixels: unsafe extern "system" fn(
                *mut c_void,
                *const c_void,
                u32,
                u32,
                *mut u8,
            ) -> i32 = std::mem::transmute(com_slot(self.wic_bitmap, 7));
            let stride = self.size * 4;
            let buf_len = (self.size as usize) * (stride as usize);
            let hr_cp = copy_pixels(
                self.wic_bitmap,
                null_mut(),
                stride,
                buf_len as u32,
                self.scratch_bgra.as_mut_ptr(),
            );
            if hr_cp < 0 {
                return None;
            }
        }

        let mut rgba = Vec::with_capacity(self.scratch_bgra.len());
        let mut any_visible = false;
        for px in self.scratch_bgra.as_chunks::<4>().0 {
            let [b, g, r, a] = *px;
            if a == 0 {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                any_visible = true;
                if a == 255 {
                    rgba.extend_from_slice(&[r, g, b, 255]);
                } else {
                    let au = a as u16;
                    let half = au / 2;
                    let r_u = (((r as u16) * 255 + half) / au).min(255) as u8;
                    let g_u = (((g as u16) * 255 + half) / au).min(255) as u8;
                    let b_u = (((b as u16) * 255 + half) / au).min(255) as u8;
                    rgba.extend_from_slice(&[r_u, g_u, b_u, a]);
                }
            }
        }

        if !any_visible {
            self.record_failed(emoji);
            return None;
        }
        Some((self.size as usize, self.size as usize, rgba))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RichToken {
    Text(String),
    Link { display: String, url: String },
    Emoji(String),
}

pub fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0x3040..=0x30FF
                | 0x31F0..=0x31FF
                | 0xF900..=0xFAFF
                | 0xFF01..=0xFFEF
        )
    })
}

pub fn contains_hangul(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c as u32, 0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF))
}

fn trim_url_trailing(raw: &str) -> &str {
    let mut s = raw;
    loop {
        if let Some(last) = s.chars().last() {
            let strip = if last == ')' {
                let opens = s.chars().filter(|&c| c == '(').count();
                let closes = s.chars().filter(|&c| c == ')').count();
                closes > opens
            } else {
                matches!(
                    last,
                    '.' | ',' | ';' | '!' | '?' | ':' | '\'' | '"' | '”' | '’' | ']' | '}' | '>'
                )
            };
            if strip {
                let cut = s.len() - last.len_utf8();
                s = &s[..cut];
                continue;
            }
        }
        break;
    }
    s
}

fn scan_url_at(rest: &str) -> Option<&str> {
    if !(rest.starts_with("https://") || rest.starts_with("http://")) {
        return None;
    }
    let mut end = rest.len();
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace()
            || ch.is_control()
            || matches!(
                ch,
                '<' | '>' | '"' | '\'' | '`' | '“' | '”' | '‘' | '’' | '「' | '」' | '【' | '】' | '（' | '）' | '。' | '，' | '、'
            )
        {
            end = idx;
            break;
        }
    }
    let clean = trim_url_trailing(&rest[..end]);
    let min_prefix = if clean.starts_with("https://") { 8 } else { 7 };
    let after_scheme = &clean[min_prefix..];
    if after_scheme.is_empty() || !after_scheme.contains('.') {
        return None;
    }
    Some(clean)
}

pub fn extract_first_http_url(text: &str) -> Option<String> {
    let mut pos = 0usize;
    while let Some(rel) = text[pos..].find("http") {
        let start = pos + rel;
        if let Some(u) = scan_url_at(&text[start..]) {
            return Some(u.to_string());
        }
        pos = start + 4;
    }
    None
}

// Sorted longest-first where prefixes overlap (`:-((` before `:(`, `:-)` before `:)`, etc.).
const ZALO_SHORTCODES: &[(&str, &str)] = &[
    (":handclap", "👏"),
    ("/-thanks", "🙏"),
    ("/-strong", "👍"),
    ("/-heart", "❤️"),
    ("/-share", "💁"),
    ("/-coffee", "☕"),
    ("/-punch", "👊"),
    ("/-weak", "👎"),
    ("/-rose", "🌹"),
    ("/-beer", "🍺"),
    ("/-cake", "🎂"),
    ("/-bome", "💣"),
    (":-bye", "👋"),
    (":wipe", "😰"),
    (":-((", "😭"),
    (":-dig", "🤧"),
    ("/-ok", "👌"),
    ("/-li", "⚡"),
    (":-)", "😊"),
    (":-D", "😃"),
    (":-d", "😃"),
    (":-*", "😘"),
    (":-h", "😤"),
    (":')", "😂"),
    (";-)", "😉"),
    (";p", "😜"),
    (";P", "😜"),
    ("8-)", "😎"),
    ("b-)", "😎"),
    (":((", "😢"),
    (":)", "😊"),
    (":D", "😄"),
    (":d", "😄"),
    (":*", "😘"),
    (":>", "😆"),
    (":p", "😛"),
    (":P", "😛"),
    (":o", "😮"),
    (":O", "😮"),
    (":$", "😳"),
    (":(", "🙁"),
    (";)", "😉"),
    (":3", "😺"),
];

fn match_zalo_shortcode(full: &str, idx: usize) -> Option<(usize, &'static str)> {
    let rest = &full[idx..];
    let prev_ch = full[..idx].chars().next_back();
    if let Some(p) = prev_ch {
        if p.is_ascii_alphanumeric() || matches!(p, '/' | ':') {
            return None;
        }
    }
    for &(code, emoji) in ZALO_SHORTCODES {
        if let Some(after) = rest.strip_prefix(code) {
            let next_ch = after.chars().next();
            if let Some(n) = next_ch {
                if n.is_ascii_alphanumeric() {
                    continue;
                }
                if !code.starts_with("/-") && matches!(n, '/' | ':') {
                    continue;
                }
            }
            return Some((code.len(), emoji));
        }
    }
    None
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c as u32, 0x1F1E6..=0x1F1FF)
}

fn is_emoji_modifier(c: char) -> bool {
    matches!(c as u32, 0x1F3FB..=0x1F3FF)
}

fn is_emoji_base_char(c: char) -> bool {
    let cp = c as u32;
    matches!(
        cp,
        0x203C
            | 0x2049
            | 0x2139
            | 0x2194..=0x21AA
            | 0x231A..=0x231B
            | 0x2328
            | 0x23CF
            | 0x23E9..=0x23FA
            | 0x24C2
            | 0x25AA..=0x25AB
            | 0x25B6
            | 0x25C0
            | 0x25FB..=0x25FE
            | 0x2600..=0x27BF
            | 0x2934..=0x2935
            | 0x2B05..=0x2B07
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0x3030
            | 0x303D
            | 0x3297
            | 0x3299
            | 0x1F000..=0x1FAFF
    )
}

fn scan_emoji_cluster(rest: &str) -> Option<usize> {
    let mut it = rest.char_indices();
    let (_, first) = it.next()?;

    // Keycap sequence: `[0-9#*](\uFE0F)?\u20E3`
    if matches!(first, '0'..='9' | '#' | '*') {
        let after_first = &rest[first.len_utf8()..];
        if let Some(after_vs) = after_first.strip_prefix('\u{FE0F}') {
            if after_vs.starts_with('\u{20E3}') {
                return Some(first.len_utf8() + '\u{FE0F}'.len_utf8() + '\u{20E3}'.len_utf8());
            }
        } else if after_first.starts_with('\u{20E3}') {
            return Some(first.len_utf8() + '\u{20E3}'.len_utf8());
        }
        return None;
    }

    // Copyright/registered/trademark emoji presentation only when followed by U+FE0F
    if matches!(first, '\u{00A9}' | '\u{00AE}' | '\u{2122}') {
        let after_first = &rest[first.len_utf8()..];
        if after_first.starts_with('\u{FE0F}') {
            return Some(first.len_utf8() + '\u{FE0F}'.len_utf8());
        }
        return None;
    }

    if is_regional_indicator(first) {
        if let Some((idx2, second)) = it.next() {
            if is_regional_indicator(second) {
                return Some(idx2 + second.len_utf8());
            }
        }
        return None;
    }

    if !is_emoji_base_char(first) {
        return None;
    }

    let mut end = first.len_utf8();
    // Respect explicit text presentation selector U+FE0E on BMP symbols
    if (first as u32) < 0x1F000 && rest[end..].starts_with('\u{FE0E}') {
        return None;
    }

    let mut codepoints = 1usize;
    let mut zwj_joins = 0usize;

    loop {
        if codepoints >= MAX_EMOJI_CLUSTER_CODEPOINTS {
            break;
        }
        let tail = &rest[end..];
        if let Some(ch) = tail.chars().next() {
            if ch == '\u{FE0F}'
                || ch == '\u{FE0E}'
                || is_emoji_modifier(ch)
                || matches!(ch as u32, 0xE0020..=0xE007F)
            {
                end += ch.len_utf8();
                codepoints += 1;
                continue;
            }
            if ch == '\u{200D}'
                && zwj_joins < MAX_EMOJI_CLUSTER_ZWJ_JOINS
                && codepoints + 2 <= MAX_EMOJI_CLUSTER_CODEPOINTS
            {
                let after_zwj = &tail[ch.len_utf8()..];
                if let Some(next_ch) = after_zwj.chars().next() {
                    if is_emoji_base_char(next_ch)
                        || is_regional_indicator(next_ch)
                        || is_emoji_modifier(next_ch)
                    {
                        end += ch.len_utf8() + next_ch.len_utf8();
                        codepoints += 2;
                        zwj_joins += 1;
                        continue;
                    }
                }
            }
        }
        break;
    }
    Some(end)
}

pub fn tokenize_rich_text(input: &str) -> Vec<RichToken> {
    let mut tokens: Vec<RichToken> = Vec::new();
    let mut text_buf = String::new();
    let flush_text = |buf: &mut String, out: &mut Vec<RichToken>| {
        if !buf.is_empty() {
            out.push(RichToken::Text(std::mem::take(buf)));
        }
    };

    let mut i = 0usize;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(url) = scan_url_at(rest) {
            flush_text(&mut text_buf, &mut tokens);
            tokens.push(RichToken::Link {
                display: url.to_string(),
                url: url.to_string(),
            });
            i += url.len();
            continue;
        }
        if let Some((len, mapped_emoji)) = match_zalo_shortcode(input, i) {
            flush_text(&mut text_buf, &mut tokens);
            tokens.push(RichToken::Emoji(mapped_emoji.to_string()));
            i += len;
            continue;
        }
        if let Some(len) = scan_emoji_cluster(rest) {
            flush_text(&mut text_buf, &mut tokens);
            tokens.push(RichToken::Emoji(rest[..len].to_string()));
            i += len;
            continue;
        }
        let ch = rest.chars().next().expect("non-empty rest");
        text_buf.push(ch);
        i += ch.len_utf8();
    }
    flush_text(&mut text_buf, &mut tokens);
    tokens
}

pub fn emoji_only_count(tokens: &[RichToken]) -> Option<usize> {
    let mut emojis = 0usize;
    for tok in tokens {
        match tok {
            RichToken::Emoji(_) => emojis += 1,
            RichToken::Text(t) if t.trim().is_empty() => {}
            _ => return None,
        }
    }
    if emojis > 0 {
        Some(emojis)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
pub struct EmojiEntry {
    pub glyph: &'static str,
    pub insert: &'static str,
    pub keywords: &'static str,
}

#[derive(Clone, Copy)]
pub struct EmojiCategory {
    pub label: &'static str,
    pub items: &'static [EmojiEntry],
}

const CAT_FACES: &[EmojiEntry] = &[
    EmojiEntry { glyph: "😀", insert: "😀", keywords: "cuoi vui grin smile" },
    EmojiEntry { glyph: "😄", insert: "😄", keywords: "cuoi tuoi happy" },
    EmojiEntry { glyph: "😁", insert: "😁", keywords: "cuoi nhe rang" },
    EmojiEntry { glyph: "😆", insert: "😆", keywords: "haha cuoi tit mat" },
    EmojiEntry { glyph: "😅", insert: "😅", keywords: "cuoi guong mo hoi" },
    EmojiEntry { glyph: "😂", insert: "😂", keywords: "cuoi ra nuoc mat lol" },
    EmojiEntry { glyph: "🤣", insert: "🤣", keywords: "cuoi lan lon rofl" },
    EmojiEntry { glyph: "😊", insert: "😊", keywords: "mim cuoi de thuong blush" },
    EmojiEntry { glyph: "😇", insert: "😇", keywords: "thien than angel" },
    EmojiEntry { glyph: "🙂", insert: "🙂", keywords: "cuoi nhe" },
    EmojiEntry { glyph: "😉", insert: "😉", keywords: "nhay mat wink" },
    EmojiEntry { glyph: "😍", insert: "😍", keywords: "yeu thich heart eyes" },
    EmojiEntry { glyph: "🥰", insert: "🥰", keywords: "yeu thuong love" },
    EmojiEntry { glyph: "😘", insert: "😘", keywords: "hon kiss gio" },
    EmojiEntry { glyph: "😋", insert: "😋", keywords: "ngon le luoi yum" },
    EmojiEntry { glyph: "😛", insert: "😛", keywords: "the luoi treu" },
    EmojiEntry { glyph: "😜", insert: "😜", keywords: "nhay mat le luoi" },
    EmojiEntry { glyph: "🤪", insert: "🤪", keywords: "nho nhang" },
    EmojiEntry { glyph: "🤨", insert: "🤨", keywords: "nghi ngo" },
    EmojiEntry { glyph: "🧐", insert: "🧐", keywords: "soi xet" },
    EmojiEntry { glyph: "🤓", insert: "🤓", keywords: "mot sach kinh can nerd" },
    EmojiEntry { glyph: "😎", insert: "😎", keywords: "ngau kinh ram cool" },
    EmojiEntry { glyph: "🤩", insert: "🤩", keywords: "sao lap lanh wow" },
    EmojiEntry { glyph: "🥳", insert: "🥳", keywords: "chuc mung tiec party" },
    EmojiEntry { glyph: "😏", insert: "😏", keywords: "cuoi nua mieng" },
    EmojiEntry { glyph: "😒", insert: "😒", keywords: "chan nan" },
    EmojiEntry { glyph: "😞", insert: "😞", keywords: "buon that vong" },
    EmojiEntry { glyph: "😔", insert: "😔", keywords: "buon ba" },
    EmojiEntry { glyph: "😢", insert: "😢", keywords: "khoc buon cry" },
    EmojiEntry { glyph: "😭", insert: "😭", keywords: "khoc to hu hu sob" },
    EmojiEntry { glyph: "😤", insert: "😤", keywords: "tuc gian phu tho" },
    EmojiEntry { glyph: "😠", insert: "😠", keywords: "gian du angry" },
    EmojiEntry { glyph: "😡", insert: "😡", keywords: "cau gat mat do" },
    EmojiEntry { glyph: "🤬", insert: "🤬", keywords: "chui tuc" },
    EmojiEntry { glyph: "🤯", insert: "🤯", keywords: "no nao soc" },
    EmojiEntry { glyph: "😳", insert: "😳", keywords: "ngai do mat" },
    EmojiEntry { glyph: "🥵", insert: "🥵", keywords: "nong buc hot" },
    EmojiEntry { glyph: "🥶", insert: "🥶", keywords: "lanh cong" },
    EmojiEntry { glyph: "😱", insert: "😱", keywords: "so hai giat minh" },
    EmojiEntry { glyph: "😨", insert: "😨", keywords: "lo so" },
    EmojiEntry { glyph: "😰", insert: "😰", keywords: "hoang hot mo hoi" },
    EmojiEntry { glyph: "🤔", insert: "🤔", keywords: "suy nghi think" },
    EmojiEntry { glyph: "🤭", insert: "🤭", keywords: "che mieng cuoi" },
    EmojiEntry { glyph: "🤫", insert: "🤫", keywords: "suyt im lang" },
    EmojiEntry { glyph: "🫡", insert: "🫡", keywords: "chao tuan lenh" },
    EmojiEntry { glyph: "🫠", insert: "🫠", keywords: "tan chay ngai" },
    EmojiEntry { glyph: "😴", insert: "😴", keywords: "ngu ngon zzz sleep" },
    EmojiEntry { glyph: "🤒", insert: "🤒", keywords: "om sot benh" },
];

const CAT_GESTURES: &[EmojiEntry] = &[
    EmojiEntry { glyph: "👍", insert: "👍", keywords: "like tot ok dong y" },
    EmojiEntry { glyph: "👎", insert: "👎", keywords: "dislike khong tot" },
    EmojiEntry { glyph: "👌", insert: "👌", keywords: "ok chuan" },
    EmojiEntry { glyph: "✌️", insert: "✌️", keywords: "hi chien thang" },
    EmojiEntry { glyph: "🤞", insert: "🤞", keywords: "may man" },
    EmojiEntry { glyph: "🤟", insert: "🤟", keywords: "yeu ban" },
    EmojiEntry { glyph: "👋", insert: "👋", keywords: "vay tay chao tam biet" },
    EmojiEntry { glyph: "👏", insert: "👏", keywords: "vo tay hoan ho" },
    EmojiEntry { glyph: "🙌", insert: "🙌", keywords: "hoan ho gio tay" },
    EmojiEntry { glyph: "🙏", insert: "🙏", keywords: "cam on xin chao lay" },
    EmojiEntry { glyph: "🤝", insert: "🤝", keywords: "bat tay hop tac" },
    EmojiEntry { glyph: "💪", insert: "💪", keywords: "co len manh me" },
    EmojiEntry { glyph: "👊", insert: "👊", keywords: "cu dam quyet tam" },
    EmojiEntry { glyph: "🫶", insert: "🫶", keywords: "tha tim tay" },
    EmojiEntry { glyph: "👀", insert: "👀", keywords: "mat nhin hong" },
    EmojiEntry { glyph: "👇", insert: "👇", keywords: "chi xuong duoi" },
    EmojiEntry { glyph: "👉", insert: "👉", keywords: "chi sang phai" },
    EmojiEntry { glyph: "👆", insert: "👆", keywords: "chi len tren" },
    EmojiEntry { glyph: "✍️", insert: "✍️", keywords: "viet ghi chu" },
    EmojiEntry { glyph: "🫂", insert: "🫂", keywords: "om chia se" },
    EmojiEntry { glyph: "🎉", insert: "🎉", keywords: "phao giay chuc mung" },
    EmojiEntry { glyph: "🎊", insert: "🎊", keywords: "le hoi" },
    EmojiEntry { glyph: "🏆", insert: "🏆", keywords: "cup vo dich" },
    EmojiEntry { glyph: "🇻🇳", insert: "🇻🇳", keywords: "viet nam co to quoc" },
];

const CAT_HEARTS: &[EmojiEntry] = &[
    EmojiEntry { glyph: "❤️", insert: "❤️", keywords: "tim do yeu love heart" },
    EmojiEntry { glyph: "🩷", insert: "🩷", keywords: "tim hong" },
    EmojiEntry { glyph: "🧡", insert: "🧡", keywords: "tim cam" },
    EmojiEntry { glyph: "💛", insert: "💛", keywords: "tim vang" },
    EmojiEntry { glyph: "💚", insert: "💚", keywords: "tim xanh la" },
    EmojiEntry { glyph: "🩵", insert: "🩵", keywords: "tim xanh nhat" },
    EmojiEntry { glyph: "💙", insert: "💙", keywords: "tim xanh duong" },
    EmojiEntry { glyph: "💜", insert: "💜", keywords: "tim tim" },
    EmojiEntry { glyph: "🖤", insert: "🖤", keywords: "tim den" },
    EmojiEntry { glyph: "🤍", insert: "🤍", keywords: "tim trang" },
    EmojiEntry { glyph: "💔", insert: "💔", keywords: "tan vo that tinh" },
    EmojiEntry { glyph: "❤️‍🔥", insert: "❤️‍🔥", keywords: "tim lua chay" },
    EmojiEntry { glyph: "💕", insert: "💕", keywords: "hai tim" },
    EmojiEntry { glyph: "💞", insert: "💞", keywords: "tim xoay" },
    EmojiEntry { glyph: "💓", insert: "💓", keywords: "tim dap" },
    EmojiEntry { glyph: "💖", insert: "💖", keywords: "tim lap lanh" },
    EmojiEntry { glyph: "💘", insert: "💘", keywords: "mui ten tinh yeu" },
    EmojiEntry { glyph: "💋", insert: "💋", keywords: "dau moi hon" },
    EmojiEntry { glyph: "🌹", insert: "🌹", keywords: "hoa hong" },
    EmojiEntry { glyph: "💐", insert: "💐", keywords: "bo hoa" },
    EmojiEntry { glyph: "🌸", insert: "🌸", keywords: "hoa anh dao" },
    EmojiEntry { glyph: "🌻", insert: "🌻", keywords: "hoa huong duong" },
    EmojiEntry { glyph: "✨", insert: "✨", keywords: "lap lanh sao" },
    EmojiEntry { glyph: "🔥", insert: "🔥", keywords: "lua chay hot" },
];

const CAT_LIFE: &[EmojiEntry] = &[
    EmojiEntry { glyph: "☕", insert: "☕", keywords: "ca phe coffee sang" },
    EmojiEntry { glyph: "🍵", insert: "🍵", keywords: "tra xanh matcha" },
    EmojiEntry { glyph: "🧋", insert: "🧋", keywords: "tra sua boba" },
    EmojiEntry { glyph: "🍺", insert: "🍺", keywords: "bia nhau beer" },
    EmojiEntry { glyph: "🍻", insert: "🍻", keywords: "can ly chuc mung" },
    EmojiEntry { glyph: "🍷", insert: "🍷", keywords: "ruou vang" },
    EmojiEntry { glyph: "🍜", insert: "🍜", keywords: "pho mi an trua" },
    EmojiEntry { glyph: "🍚", insert: "🍚", keywords: "com" },
    EmojiEntry { glyph: "🍕", insert: "🍕", keywords: "pizza" },
    EmojiEntry { glyph: "🎂", insert: "🎂", keywords: "banh sinh nhat" },
    EmojiEntry { glyph: "🎁", insert: "🎁", keywords: "qua tang" },
    EmojiEntry { glyph: "💰", insert: "💰", keywords: "tien giau" },
    EmojiEntry { glyph: "💸", insert: "💸", keywords: "tieu tien bay" },
    EmojiEntry { glyph: "💻", insert: "💻", keywords: "laptop may tinh code" },
    EmojiEntry { glyph: "📱", insert: "📱", keywords: "dien thoai phone" },
    EmojiEntry { glyph: "🚀", insert: "🚀", keywords: "ten lua phong" },
    EmojiEntry { glyph: "⚡", insert: "⚡", keywords: "set nhanh" },
    EmojiEntry { glyph: "✅", insert: "✅", keywords: "xong hoan thanh check" },
    EmojiEntry { glyph: "❌", insert: "❌", keywords: "sai huy x" },
    EmojiEntry { glyph: "⚠️", insert: "⚠️", keywords: "canh bao warning" },
    EmojiEntry { glyph: "📌", insert: "📌", keywords: "ghim pin" },
    EmojiEntry { glyph: "🔗", insert: "🔗", keywords: "lien ket link" },
    EmojiEntry { glyph: "☀️", insert: "☀️", keywords: "mat troi nang" },
    EmojiEntry { glyph: "🌙", insert: "🌙", keywords: "mat trang toi" },
];

const CAT_ZALO: &[EmojiEntry] = &[
    EmojiEntry { glyph: "❤️", insert: "/-heart", keywords: "zalo tim heart" },
    EmojiEntry { glyph: "👍", insert: "/-strong", keywords: "zalo like strong" },
    EmojiEntry { glyph: "👎", insert: "/-weak", keywords: "zalo dislike weak" },
    EmojiEntry { glyph: "👌", insert: "/-ok", keywords: "zalo ok" },
    EmojiEntry { glyph: "🙏", insert: "/-thanks", keywords: "zalo cam on thanks" },
    EmojiEntry { glyph: "🌹", insert: "/-rose", keywords: "zalo hoa hong rose" },
    EmojiEntry { glyph: "☕", insert: "/-coffee", keywords: "zalo ca phe coffee" },
    EmojiEntry { glyph: "🍺", insert: "/-beer", keywords: "zalo bia beer" },
    EmojiEntry { glyph: "🎂", insert: "/-cake", keywords: "zalo banh sinh nhat cake" },
    EmojiEntry { glyph: "👊", insert: "/-punch", keywords: "zalo dam punch" },
    EmojiEntry { glyph: "⚡", insert: "/-li", keywords: "zalo set" },
    EmojiEntry { glyph: "💣", insert: "/-bome", keywords: "zalo bom" },
    EmojiEntry { glyph: "😊", insert: ":)", keywords: "zalo cuoi" },
    EmojiEntry { glyph: "😄", insert: ":D", keywords: "zalo cuoi to" },
    EmojiEntry { glyph: "😂", insert: ":')", keywords: "zalo cuoi ra nuoc mat" },
    EmojiEntry { glyph: "😆", insert: ":>", keywords: "zalo haha" },
    EmojiEntry { glyph: "😘", insert: ":*", keywords: "zalo hon" },
    EmojiEntry { glyph: "😜", insert: ";p", keywords: "zalo le luoi" },
    EmojiEntry { glyph: "😮", insert: ":o", keywords: "zalo ngac nhien" },
    EmojiEntry { glyph: "😢", insert: ":((", keywords: "zalo khoc" },
    EmojiEntry { glyph: "😎", insert: "8-)", keywords: "zalo ngau" },
    EmojiEntry { glyph: "👏", insert: ":handclap", keywords: "zalo vo tay" },
    EmojiEntry { glyph: "👋", insert: ":-bye", keywords: "zalo bye" },
    EmojiEntry { glyph: "😤", insert: ":-h", keywords: "zalo gian" },
];

const CATEGORIES: &[EmojiCategory] = &[
    EmojiCategory { label: "Cảm xúc", items: CAT_FACES },
    EmojiCategory { label: "Cử chỉ", items: CAT_GESTURES },
    EmojiCategory { label: "Tim", items: CAT_HEARTS },
    EmojiCategory { label: "Đời sống", items: CAT_LIFE },
    EmojiCategory { label: "Zalo", items: CAT_ZALO },
];

pub fn emoji_categories() -> &'static [EmojiCategory] {
    CATEGORIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct2d_renders_full_color_windows_emojis() {
        let mut renderer = ColorEmojiRenderer::new(48)
            .expect("Windows 10/11 Direct2D + WIC + DirectWrite color emoji renderer should init");
        for sample in ["😂", "🫠", "❤️‍🔥", "🚀"] {
            let (w, h, rgba) = renderer
                .render_rgba(sample)
                .unwrap_or_else(|| panic!("expected rendered RGBA for {sample}"));
            assert_eq!(w, 48);
            assert_eq!(h, 48);
            assert_eq!(rgba.len(), 48 * 48 * 4);
            let mut opaque = 0usize;
            let mut chromatic = 0usize;
            for px in rgba.as_chunks::<4>().0 {
                if px[3] > 20 {
                    opaque += 1;
                    if px[0] != px[1] || px[1] != px[2] {
                        chromatic += 1;
                    }
                }
            }
            assert!(
                opaque > 50,
                "expected visible opaque pixels for {sample}, got {opaque}"
            );
            assert!(
                chromatic > 10,
                "expected color emoji RGB pixels (not monochrome glyph) for {sample}, got {chromatic}"
            );
        }
        let (w, h, flag_rgba) = renderer
            .render_rgba("🇻🇳")
            .expect("flag indicator pair should render crisply via Direct2D");
        assert_eq!((w, h), (48, 48));
        let flag_opaque = flag_rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 20)
            .count();
        assert!(
            flag_opaque > 20,
            "expected visible opaque pixels for flag sequence, got {flag_opaque}"
        );
    }

    #[test]
    fn tokenize_rich_text_splits_urls_unicode_emojis_and_zalo_shortcodes() {
        let input = "19:51 Xem https://x.com/user/status/123, cười 😂 với ❤️‍🔥 /-heart và 🇻🇳 nhé! :D";
        let tokens = tokenize_rich_text(input);
        assert!(tokens.contains(&RichToken::Link {
            display: "https://x.com/user/status/123".to_string(),
            url: "https://x.com/user/status/123".to_string(),
        }));
        assert!(tokens.contains(&RichToken::Emoji("😂".to_string())));
        assert!(tokens.contains(&RichToken::Emoji("❤️‍🔥".to_string())));
        assert!(tokens.contains(&RichToken::Emoji("🇻🇳".to_string())));
        assert!(tokens.contains(&RichToken::Emoji("❤️".to_string())));
        assert!(tokens.contains(&RichToken::Emoji("😄".to_string())));
        // Timestamps like `19:51` or `/status/` must remain plain text or URL, not shortcodes
        assert!(tokens
            .iter()
            .any(|t| matches!(t, RichToken::Text(s) if s.starts_with("19:51 "))));
    }

    #[test]
    fn extract_first_http_url_handles_punctuation_and_trailing_quotes() {
        assert_eq!(
            extract_first_http_url("Check \"https://github.com/xomno01/LVZ\"!").as_deref(),
            Some("https://github.com/xomno01/LVZ")
        );
        assert_eq!(
            extract_first_http_url("No link here at 19:51"),
            None
        );
    }

    #[test]
    fn cjk_and_hangul_detectors_distinguish_scripts() {
        assert!(contains_cjk("你好 Antigravity"));
        assert!(!contains_cjk("Xin chào Việt Nam 😂"));
        assert!(contains_hangul("안녕하세요"));
        assert!(!contains_hangul("你好"));
    }

    #[test]
    fn scan_emoji_cluster_caps_extreme_zwj_and_modifier_chains() {
        let mut huge_zwj = String::from("😀");
        for _ in 0..400 {
            huge_zwj.push('\u{200D}');
            huge_zwj.push('😀');
        }
        let len = scan_emoji_cluster(&huge_zwj).expect("leading emoji must scan");
        let cluster = &huge_zwj[..len];
        let cp_count = cluster.chars().count();
        let zwj_count = cluster.chars().filter(|&c| c == '\u{200D}').count();
        assert!(
            cp_count <= MAX_EMOJI_CLUSTER_CODEPOINTS,
            "cluster codepoints {cp_count} exceeded cap {MAX_EMOJI_CLUSTER_CODEPOINTS}"
        );
        assert!(
            zwj_count <= MAX_EMOJI_CLUSTER_ZWJ_JOINS,
            "cluster ZWJ count {zwj_count} exceeded cap {MAX_EMOJI_CLUSTER_ZWJ_JOINS}"
        );

        let mut huge_vs16 = String::from("😀");
        for _ in 0..400 {
            huge_vs16.push('\u{FE0F}');
        }
        let vs_len = scan_emoji_cluster(&huge_vs16).expect("emoji + VS16 must scan");
        assert!(huge_vs16[..vs_len].chars().count() <= MAX_EMOJI_CLUSTER_CODEPOINTS);

        // Tokenizer must never produce an unbounded RichToken::Emoji even on adversarial ZWJ spam
        let tokens = tokenize_rich_text(&huge_zwj);
        for tok in tokens {
            if let RichToken::Emoji(e) = tok {
                assert!(e.chars().count() <= MAX_EMOJI_CLUSTER_CODEPOINTS);
                assert!(e.chars().filter(|&c| c == '\u{200D}').count() <= MAX_EMOJI_CLUSTER_ZWJ_JOINS);
            }
        }

        // Legitimate complex multi-codepoint emojis must remain intact
        for valid in ["👨‍👩‍👧‍👦", "❤️‍🔥", "🇻🇳", "1️⃣", "👩🏽‍💻"] {
            let l = scan_emoji_cluster(valid)
                .unwrap_or_else(|| panic!("expected valid emoji cluster for {valid}"));
            assert_eq!(l, valid.len(), "valid emoji {valid} must not be truncated");
        }
    }

    #[test]
    fn negative_cache_records_invisible_glyphs_and_stays_bounded() {
        let mut renderer = ColorEmojiRenderer::new(48)
            .expect("Windows 10/11 Direct2D + WIC + DirectWrite color emoji renderer should init");
        // Zero-width space produces no visible ink pixels -> returns None and populates negative cache
        assert!(renderer.render_rgba("\u{200B}").is_none());
        assert!(renderer.failed_cache.contains("\u{200B}"));
        assert!(renderer.render_rgba("\u{200B}").is_none());

        // Eviction keeps failed_cache strictly bounded by MAX_NEGATIVE_CACHE
        for i in 0..(MAX_NEGATIVE_CACHE + 64) {
            renderer.record_failed(&format!("bad_{i}"));
        }
        assert!(renderer.failed_cache.len() <= MAX_NEGATIVE_CACHE);
        assert_eq!(renderer.failed_cache.len(), renderer.failed_order.len());
    }
}
