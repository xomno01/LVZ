//! Multi-style GPU UI theme engine for LVZ (including Antigravity Obsidian Prism).

use crate::storage::Storage;
use egui::{Color32, CornerRadius, Painter, Rect, Stroke, Vec2};
use std::path::Path;

const THEME_FILE_NAME: &str = "ui_theme.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreset {
    ObsidianPrism,
    ZaloClassic,
    NordicSlate,
    WarmPaper,
    TerminalMatrix,
    TokyoNight,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 6] = [
        ThemePreset::ObsidianPrism,
        ThemePreset::ZaloClassic,
        ThemePreset::NordicSlate,
        ThemePreset::WarmPaper,
        ThemePreset::TerminalMatrix,
        ThemePreset::TokyoNight,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            ThemePreset::ObsidianPrism => "obsidian_prism",
            ThemePreset::ZaloClassic => "zalo_classic",
            ThemePreset::NordicSlate => "nordic_slate",
            ThemePreset::WarmPaper => "warm_paper",
            ThemePreset::TerminalMatrix => "terminal_matrix",
            ThemePreset::TokyoNight => "tokyo_night",
        }
    }

    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "obsidian_prism" => ThemePreset::ObsidianPrism,
            "zalo_classic" => ThemePreset::ZaloClassic,
            "nordic_slate" => ThemePreset::NordicSlate,
            "warm_paper" => ThemePreset::WarmPaper,
            "terminal_matrix" => ThemePreset::TerminalMatrix,
            "tokyo_night" => ThemePreset::TokyoNight,
            _ => ThemePreset::ObsidianPrism,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            ThemePreset::ObsidianPrism => "Obsidian Prism",
            ThemePreset::ZaloClassic => "Zalo Classic",
            ThemePreset::NordicSlate => "Nordic Slate",
            ThemePreset::WarmPaper => "Warm Paper",
            ThemePreset::TerminalMatrix => "Terminal Matrix",
            ThemePreset::TokyoNight => "Tokyo Night",
        }
    }

    pub const fn tagline(self) -> &'static str {
        match self {
            ThemePreset::ObsidianPrism => "Antigravity tối sâu + viền quang phổ sắc nét",
            ThemePreset::ZaloClassic => "Sáng hiện đại với thanh xanh dương quen thuộc",
            ThemePreset::NordicSlate => "Xám Bắc Âu dịu mắt, bong bóng bo tròn lớn",
            ThemePreset::WarmPaper => "Giấy ấm biên tập đọc lâu không mỏi mắt",
            ThemePreset::TerminalMatrix => "Đen carbon phosphor xanh lá, góc vuông kỹ thuật",
            ThemePreset::TokyoNight => "Neon đêm chàm tím tương phản cao",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL
            .iter()
            .position(|&p| p == self)
            .unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join(THEME_FILE_NAME))
            .map(|s| Self::from_id(&s))
            .unwrap_or(ThemePreset::ObsidianPrism)
    }

    pub fn save_to_dir(self, dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join(THEME_FILE_NAME), self.id());
    }

    pub fn load_saved() -> Self {
        Self::load_from_dir(&Storage::data_dir())
    }

    pub fn save(self) {
        self.save_to_dir(&Storage::data_dir());
    }

    pub const fn spec(self) -> ThemeSpec {
        match self {
            ThemePreset::ObsidianPrism => ThemeSpec {
                is_dark: true,
                has_prism_accents: true,
                rail_bg: Color32::from_rgb(8, 10, 15),
                rail_icon_fg: Color32::from_rgb(203, 213, 225),
                rail_icon_hover_bg: Color32::from_rgb(24, 32, 48),
                rail_icon_active_bg: Color32::from_rgb(22, 42, 70),
                rail_icon_active_fg: Color32::from_rgb(56, 189, 248),
                sidebar_bg: Color32::from_rgb(13, 16, 23),
                sidebar_item_hover: Color32::from_rgb(20, 26, 39),
                sidebar_item_selected: Color32::from_rgb(22, 33, 54),
                sidebar_selected_bar: Color32::from_rgb(56, 189, 248),
                chat_bg: Color32::from_rgb(7, 9, 14),
                header_bg: Color32::from_rgb(12, 16, 24),
                composer_bg: Color32::from_rgb(11, 15, 23),
                card_bg: Color32::from_rgb(18, 23, 35),
                input_bg: Color32::from_rgb(9, 12, 19),
                border: Color32::from_rgb(31, 39, 55),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(148, 163, 184),
                accent: Color32::from_rgb(56, 189, 248),
                accent_fg: Color32::from_rgb(6, 12, 20),
                self_bubble_bg: Color32::from_rgb(19, 35, 63),
                self_bubble_border: Color32::from_rgb(42, 82, 132),
                self_bubble_text: Color32::from_rgb(241, 245, 249),
                self_bubble_meta: Color32::from_rgb(165, 194, 224),
                peer_bubble_bg: Color32::from_rgb(18, 23, 34),
                peer_bubble_border: Color32::from_rgb(35, 43, 61),
                peer_bubble_text: Color32::from_rgb(226, 232, 240),
                peer_bubble_meta: Color32::from_rgb(148, 163, 184),
                quote_bg: Color32::from_rgb(26, 36, 56),
                quote_bar: Color32::from_rgb(56, 189, 248),
                badge_bg: Color32::from_rgb(56, 189, 248),
                badge_fg: Color32::from_rgb(7, 10, 16),
                online_dot: Color32::from_rgb(45, 212, 191),
                warn_fg: Color32::from_rgb(245, 158, 11),
                error_fg: Color32::from_rgb(244, 63, 94),
                window_radius: 10,
                card_radius: 10,
                widget_radius: 7,
                bubble_radius: 10,
            },
            ThemePreset::ZaloClassic => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                rail_bg: Color32::from_rgb(0, 104, 255),
                rail_icon_fg: Color32::WHITE,
                rail_icon_hover_bg: Color32::from_rgb(26, 122, 255),
                rail_icon_active_bg: Color32::from_rgb(0, 82, 204),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::WHITE,
                sidebar_item_hover: Color32::from_rgb(243, 246, 251),
                sidebar_item_selected: Color32::from_rgb(229, 239, 255),
                sidebar_selected_bar: Color32::from_rgb(0, 104, 255),
                chat_bg: Color32::from_rgb(235, 240, 247),
                header_bg: Color32::WHITE,
                composer_bg: Color32::WHITE,
                card_bg: Color32::from_rgb(245, 248, 253),
                input_bg: Color32::from_rgb(242, 245, 250),
                border: Color32::from_rgb(220, 226, 235),
                text_primary: Color32::from_rgb(24, 30, 41),
                text_muted: Color32::from_rgb(104, 114, 130),
                accent: Color32::from_rgb(0, 104, 255),
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(229, 239, 255),
                self_bubble_border: Color32::from_rgb(198, 219, 252),
                self_bubble_text: Color32::from_rgb(24, 30, 41),
                self_bubble_meta: Color32::from_rgb(94, 109, 132),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(226, 232, 240),
                peer_bubble_text: Color32::from_rgb(24, 30, 41),
                peer_bubble_meta: Color32::from_rgb(104, 114, 130),
                quote_bg: Color32::from_rgb(219, 232, 252),
                quote_bar: Color32::from_rgb(0, 104, 255),
                badge_bg: Color32::from_rgb(225, 55, 55),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(22, 163, 74),
                warn_fg: Color32::from_rgb(217, 119, 6),
                error_fg: Color32::from_rgb(220, 38, 38),
                window_radius: 8,
                card_radius: 12,
                widget_radius: 6,
                bubble_radius: 12,
            },
            ThemePreset::NordicSlate => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                rail_bg: Color32::from_rgb(24, 28, 34),
                rail_icon_fg: Color32::from_rgb(173, 186, 199),
                rail_icon_hover_bg: Color32::from_rgb(38, 44, 54),
                rail_icon_active_bg: Color32::from_rgb(45, 59, 78),
                rail_icon_active_fg: Color32::from_rgb(88, 166, 255),
                sidebar_bg: Color32::from_rgb(34, 39, 46),
                sidebar_item_hover: Color32::from_rgb(41, 47, 56),
                sidebar_item_selected: Color32::from_rgb(44, 56, 74),
                sidebar_selected_bar: Color32::from_rgb(88, 166, 255),
                chat_bg: Color32::from_rgb(28, 33, 40),
                header_bg: Color32::from_rgb(34, 39, 46),
                composer_bg: Color32::from_rgb(34, 39, 46),
                card_bg: Color32::from_rgb(45, 51, 59),
                input_bg: Color32::from_rgb(28, 33, 40),
                border: Color32::from_rgb(68, 76, 86),
                text_primary: Color32::from_rgb(205, 217, 229),
                text_muted: Color32::from_rgb(139, 148, 158),
                accent: Color32::from_rgb(88, 166, 255),
                accent_fg: Color32::from_rgb(16, 22, 30),
                self_bubble_bg: Color32::from_rgb(40, 68, 102),
                self_bubble_border: Color32::from_rgb(66, 106, 152),
                self_bubble_text: Color32::from_rgb(230, 238, 248),
                self_bubble_meta: Color32::from_rgb(174, 194, 218),
                peer_bubble_bg: Color32::from_rgb(45, 51, 59),
                peer_bubble_border: Color32::from_rgb(68, 76, 86),
                peer_bubble_text: Color32::from_rgb(205, 217, 229),
                peer_bubble_meta: Color32::from_rgb(139, 148, 158),
                quote_bg: Color32::from_rgb(54, 62, 74),
                quote_bar: Color32::from_rgb(88, 166, 255),
                badge_bg: Color32::from_rgb(88, 166, 255),
                badge_fg: Color32::from_rgb(20, 24, 31),
                online_dot: Color32::from_rgb(63, 185, 80),
                warn_fg: Color32::from_rgb(210, 153, 34),
                error_fg: Color32::from_rgb(248, 81, 73),
                window_radius: 12,
                card_radius: 14,
                widget_radius: 9,
                bubble_radius: 14,
            },
            ThemePreset::WarmPaper => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                rail_bg: Color32::from_rgb(43, 36, 30),
                rail_icon_fg: Color32::from_rgb(232, 224, 210),
                rail_icon_hover_bg: Color32::from_rgb(62, 52, 43),
                rail_icon_active_bg: Color32::from_rgb(27, 107, 86),
                rail_icon_active_fg: Color32::from_rgb(250, 247, 240),
                sidebar_bg: Color32::from_rgb(236, 229, 216),
                sidebar_item_hover: Color32::from_rgb(228, 219, 203),
                sidebar_item_selected: Color32::from_rgb(216, 228, 220),
                sidebar_selected_bar: Color32::from_rgb(27, 107, 86),
                chat_bg: Color32::from_rgb(245, 240, 230),
                header_bg: Color32::from_rgb(250, 247, 240),
                composer_bg: Color32::from_rgb(250, 247, 240),
                card_bg: Color32::from_rgb(252, 250, 245),
                input_bg: Color32::from_rgb(243, 238, 228),
                border: Color32::from_rgb(212, 203, 187),
                text_primary: Color32::from_rgb(44, 37, 30),
                text_muted: Color32::from_rgb(112, 101, 88),
                accent: Color32::from_rgb(27, 107, 86),
                accent_fg: Color32::from_rgb(250, 247, 240),
                self_bubble_bg: Color32::from_rgb(220, 236, 230),
                self_bubble_border: Color32::from_rgb(176, 210, 197),
                self_bubble_text: Color32::from_rgb(26, 46, 39),
                self_bubble_meta: Color32::from_rgb(76, 108, 97),
                peer_bubble_bg: Color32::from_rgb(252, 250, 245),
                peer_bubble_border: Color32::from_rgb(214, 205, 189),
                peer_bubble_text: Color32::from_rgb(44, 37, 30),
                peer_bubble_meta: Color32::from_rgb(112, 101, 88),
                quote_bg: Color32::from_rgb(230, 222, 208),
                quote_bar: Color32::from_rgb(180, 83, 9),
                badge_bg: Color32::from_rgb(180, 83, 9),
                badge_fg: Color32::from_rgb(252, 250, 245),
                online_dot: Color32::from_rgb(27, 107, 86),
                warn_fg: Color32::from_rgb(180, 83, 9),
                error_fg: Color32::from_rgb(185, 28, 28),
                window_radius: 6,
                card_radius: 6,
                widget_radius: 4,
                bubble_radius: 6,
            },
            ThemePreset::TerminalMatrix => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                rail_bg: Color32::from_rgb(5, 8, 6),
                rail_icon_fg: Color32::from_rgb(134, 239, 172),
                rail_icon_hover_bg: Color32::from_rgb(16, 36, 23),
                rail_icon_active_bg: Color32::from_rgb(20, 56, 34),
                rail_icon_active_fg: Color32::from_rgb(74, 222, 128),
                sidebar_bg: Color32::from_rgb(11, 18, 13),
                sidebar_item_hover: Color32::from_rgb(16, 29, 20),
                sidebar_item_selected: Color32::from_rgb(17, 41, 27),
                sidebar_selected_bar: Color32::from_rgb(34, 197, 94),
                chat_bg: Color32::from_rgb(6, 10, 7),
                header_bg: Color32::from_rgb(10, 16, 12),
                composer_bg: Color32::from_rgb(10, 16, 12),
                card_bg: Color32::from_rgb(14, 24, 17),
                input_bg: Color32::from_rgb(7, 12, 9),
                border: Color32::from_rgb(31, 66, 44),
                text_primary: Color32::from_rgb(220, 252, 231),
                text_muted: Color32::from_rgb(110, 178, 135),
                accent: Color32::from_rgb(34, 197, 94),
                accent_fg: Color32::from_rgb(5, 14, 8),
                self_bubble_bg: Color32::from_rgb(15, 38, 23),
                self_bubble_border: Color32::from_rgb(34, 197, 94),
                self_bubble_text: Color32::from_rgb(220, 252, 231),
                self_bubble_meta: Color32::from_rgb(134, 239, 172),
                peer_bubble_bg: Color32::from_rgb(12, 20, 15),
                peer_bubble_border: Color32::from_rgb(31, 66, 44),
                peer_bubble_text: Color32::from_rgb(187, 247, 208),
                peer_bubble_meta: Color32::from_rgb(110, 178, 135),
                quote_bg: Color32::from_rgb(18, 34, 24),
                quote_bar: Color32::from_rgb(74, 222, 128),
                badge_bg: Color32::from_rgb(34, 197, 94),
                badge_fg: Color32::from_rgb(5, 12, 7),
                online_dot: Color32::from_rgb(74, 222, 128),
                warn_fg: Color32::from_rgb(250, 204, 21),
                error_fg: Color32::from_rgb(248, 113, 113),
                window_radius: 2,
                card_radius: 3,
                widget_radius: 2,
                bubble_radius: 4,
            },
            ThemePreset::TokyoNight => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                rail_bg: Color32::from_rgb(22, 22, 30),
                rail_icon_fg: Color32::from_rgb(169, 177, 214),
                rail_icon_hover_bg: Color32::from_rgb(36, 40, 59),
                rail_icon_active_bg: Color32::from_rgb(47, 57, 92),
                rail_icon_active_fg: Color32::from_rgb(122, 162, 247),
                sidebar_bg: Color32::from_rgb(26, 27, 38),
                sidebar_item_hover: Color32::from_rgb(34, 37, 54),
                sidebar_item_selected: Color32::from_rgb(40, 46, 72),
                sidebar_selected_bar: Color32::from_rgb(122, 162, 247),
                chat_bg: Color32::from_rgb(19, 20, 28),
                header_bg: Color32::from_rgb(26, 27, 38),
                composer_bg: Color32::from_rgb(26, 27, 38),
                card_bg: Color32::from_rgb(36, 40, 59),
                input_bg: Color32::from_rgb(20, 22, 31),
                border: Color32::from_rgb(52, 59, 88),
                text_primary: Color32::from_rgb(192, 202, 245),
                text_muted: Color32::from_rgb(120, 132, 174),
                accent: Color32::from_rgb(122, 162, 247),
                accent_fg: Color32::from_rgb(22, 22, 30),
                self_bubble_bg: Color32::from_rgb(37, 46, 80),
                self_bubble_border: Color32::from_rgb(90, 120, 198),
                self_bubble_text: Color32::from_rgb(220, 228, 255),
                self_bubble_meta: Color32::from_rgb(154, 174, 232),
                peer_bubble_bg: Color32::from_rgb(36, 40, 59),
                peer_bubble_border: Color32::from_rgb(56, 63, 94),
                peer_bubble_text: Color32::from_rgb(192, 202, 245),
                peer_bubble_meta: Color32::from_rgb(120, 132, 174),
                quote_bg: Color32::from_rgb(44, 50, 74),
                quote_bar: Color32::from_rgb(187, 154, 247),
                badge_bg: Color32::from_rgb(247, 118, 142),
                badge_fg: Color32::from_rgb(22, 22, 30),
                online_dot: Color32::from_rgb(115, 218, 202),
                warn_fg: Color32::from_rgb(224, 175, 104),
                error_fg: Color32::from_rgb(247, 118, 142),
                window_radius: 10,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ThemeSpec {
    pub is_dark: bool,
    pub has_prism_accents: bool,
    pub rail_bg: Color32,
    pub rail_icon_fg: Color32,
    pub rail_icon_hover_bg: Color32,
    pub rail_icon_active_bg: Color32,
    pub rail_icon_active_fg: Color32,
    pub sidebar_bg: Color32,
    pub sidebar_item_hover: Color32,
    pub sidebar_item_selected: Color32,
    pub sidebar_selected_bar: Color32,
    pub chat_bg: Color32,
    pub header_bg: Color32,
    pub composer_bg: Color32,
    pub card_bg: Color32,
    pub input_bg: Color32,
    pub border: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_fg: Color32,
    pub self_bubble_bg: Color32,
    pub self_bubble_border: Color32,
    pub self_bubble_text: Color32,
    pub self_bubble_meta: Color32,
    pub peer_bubble_bg: Color32,
    pub peer_bubble_border: Color32,
    pub peer_bubble_text: Color32,
    pub peer_bubble_meta: Color32,
    pub quote_bg: Color32,
    pub quote_bar: Color32,
    pub badge_bg: Color32,
    pub badge_fg: Color32,
    pub online_dot: Color32,
    pub warn_fg: Color32,
    pub error_fg: Color32,
    pub window_radius: u8,
    pub card_radius: u8,
    pub widget_radius: u8,
    pub bubble_radius: u8,
}

const PRISM_STOPS: [Color32; 4] = [
    Color32::from_rgb(56, 189, 248),  // prism cyan
    Color32::from_rgb(129, 140, 248), // prism indigo
    Color32::from_rgb(45, 212, 191),  // prism teal
    Color32::from_rgb(245, 158, 11),  // prism amber
];

/// Paints a crisp multi-stop spectrum hairline for Antigravity Obsidian Prism styling.
pub fn paint_prism_hairline(painter: &Painter, rect: Rect) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let horizontal = rect.width() >= rect.height();
    let count = PRISM_STOPS.len() as f32;
    for (i, &col) in PRISM_STOPS.iter().enumerate() {
        let t0 = (i as f32) / count;
        let t1 = ((i + 1) as f32) / count;
        let seg = if horizontal {
            let x0 = rect.left() + rect.width() * t0;
            let x1 = rect.left() + rect.width() * t1;
            Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1, rect.bottom()))
        } else {
            let y0 = rect.top() + rect.height() * t0;
            let y1 = rect.top() + rect.height() * t1;
            Rect::from_min_max(egui::pos2(rect.left(), y0), egui::pos2(rect.right(), y1))
        };
        painter.rect_filled(seg, CornerRadius::ZERO, col);
    }
}

/// Paints a miniature 3-pane LVZ preview card thumbnail for the style selector modal.
pub fn paint_theme_preview(painter: &Painter, rect: Rect, preset: ThemePreset, selected: bool) {
    let t = preset.spec();
    let cr = CornerRadius::same(t.card_radius.min(8));
    painter.rect_filled(rect, cr, t.chat_bg);

    let rail_w = (rect.width() * 0.14).round().max(12.0);
    let side_w = (rect.width() * 0.28).round().max(26.0);

    let rail_r = Rect::from_min_max(rect.min, egui::pos2(rect.left() + rail_w, rect.bottom()));
    painter.rect_filled(
        rail_r,
        CornerRadius {
            nw: t.card_radius.min(8),
            sw: t.card_radius.min(8),
            ne: 0,
            se: 0,
        },
        t.rail_bg,
    );

    let side_r = Rect::from_min_max(
        egui::pos2(rail_r.right(), rect.top()),
        egui::pos2(rail_r.right() + side_w, rect.bottom()),
    );
    painter.rect_filled(side_r, CornerRadius::ZERO, t.sidebar_bg);

    let side_row = Rect::from_min_size(
        egui::pos2(side_r.left() + 4.0, side_r.top() + 10.0),
        Vec2::new(side_r.width() - 8.0, 12.0),
    );
    painter.rect_filled(side_row, CornerRadius::same(3), t.sidebar_item_selected);
    painter.circle_filled(
        egui::pos2(rail_r.center().x, rail_r.top() + 14.0),
        4.0,
        t.rail_icon_active_fg,
    );

    let chat_x = side_r.right() + 6.0;
    let bubble_w = (rect.right() - chat_x - 8.0).max(20.0);
    let peer_r = Rect::from_min_size(
        egui::pos2(chat_x, rect.top() + 10.0),
        Vec2::new((bubble_w * 0.65).max(16.0), 12.0),
    );
    painter.rect(
        peer_r,
        CornerRadius::same(t.bubble_radius.min(6)),
        t.peer_bubble_bg,
        Stroke::new(1.0_f32, t.peer_bubble_border),
        egui::StrokeKind::Inside,
    );

    let self_w = (bubble_w * 0.68).max(16.0);
    let self_r = Rect::from_min_size(
        egui::pos2(rect.right() - 8.0 - self_w, rect.top() + 28.0),
        Vec2::new(self_w, 13.0),
    );
    painter.rect(
        self_r,
        CornerRadius::same(t.bubble_radius.min(6)),
        t.self_bubble_bg,
        Stroke::new(1.0_f32, t.self_bubble_border),
        egui::StrokeKind::Inside,
    );

    if t.has_prism_accents {
        let strip = Rect::from_min_size(rect.min, Vec2::new(rect.width(), 2.5));
        paint_prism_hairline(painter, strip);
    }

    let stroke = if selected {
        Stroke::new(2.0_f32, t.accent)
    } else {
        Stroke::new(1.0_f32, t.border)
    };
    painter.rect_stroke(rect, cr, stroke, egui::StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn all_presets_roundtrip_id_and_have_distinct_palettes() {
        let mut ids = HashSet::new();
        let mut chat_bgs = HashSet::new();
        for &preset in &ThemePreset::ALL {
            let id = preset.id();
            assert!(ids.insert(id), "duplicate preset id: {id}");
            assert_eq!(ThemePreset::from_id(id), preset);
            let spec = preset.spec();
            chat_bgs.insert((spec.chat_bg.r(), spec.chat_bg.g(), spec.chat_bg.b()));
            assert_ne!(spec.text_primary, spec.chat_bg);
            assert_ne!(spec.self_bubble_text, spec.self_bubble_bg);
            assert_ne!(spec.peer_bubble_text, spec.peer_bubble_bg);
        }
        assert_eq!(chat_bgs.len(), ThemePreset::ALL.len());
        assert_eq!(ThemePreset::ALL.len(), 6);
        assert!(ThemePreset::ObsidianPrism.spec().has_prism_accents);
        assert!(!ThemePreset::ZaloClassic.spec().is_dark);
        assert!(!ThemePreset::WarmPaper.spec().is_dark);
    }

    #[test]
    fn unknown_theme_id_falls_back_cleanly_and_persists() {
        assert_eq!(ThemePreset::from_id("does_not_exist"), ThemePreset::ObsidianPrism);
        let tmp = std::env::temp_dir().join(format!("lvz_theme_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(ThemePreset::load_from_dir(&tmp), ThemePreset::ObsidianPrism);
        ThemePreset::WarmPaper.save_to_dir(&tmp);
        assert_eq!(ThemePreset::load_from_dir(&tmp), ThemePreset::WarmPaper);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
