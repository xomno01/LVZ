//! Multi-style GPU UI theme engine for LVZ (Pastel Gradient System + Antigravity Obsidian Prism).

use crate::storage::Storage;
use egui::{Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2};
use std::path::Path;

const THEME_FILE_NAME: &str = "ui_theme.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreset {
    PastelAura,
    PastelMint,
    PastelDusk,
    ObsidianPrism,
    ZaloClassic,
    WarmPaper,
    NordicSlate,
    TerminalMatrix,
    TokyoNight,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 9] = [
        ThemePreset::PastelAura,
        ThemePreset::PastelMint,
        ThemePreset::PastelDusk,
        ThemePreset::ObsidianPrism,
        ThemePreset::ZaloClassic,
        ThemePreset::WarmPaper,
        ThemePreset::NordicSlate,
        ThemePreset::TerminalMatrix,
        ThemePreset::TokyoNight,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => "pastel_aura",
            ThemePreset::PastelMint => "pastel_mint",
            ThemePreset::PastelDusk => "pastel_dusk",
            ThemePreset::ObsidianPrism => "obsidian_prism",
            ThemePreset::ZaloClassic => "zalo_classic",
            ThemePreset::WarmPaper => "warm_paper",
            ThemePreset::NordicSlate => "nordic_slate",
            ThemePreset::TerminalMatrix => "terminal_matrix",
            ThemePreset::TokyoNight => "tokyo_night",
        }
    }

    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pastel_aura" => ThemePreset::PastelAura,
            "pastel_mint" => ThemePreset::PastelMint,
            "pastel_dusk" => ThemePreset::PastelDusk,
            "obsidian_prism" => ThemePreset::ObsidianPrism,
            "zalo_classic" => ThemePreset::ZaloClassic,
            "nordic_slate" => ThemePreset::NordicSlate,
            "warm_paper" => ThemePreset::WarmPaper,
            "terminal_matrix" => ThemePreset::TerminalMatrix,
            "tokyo_night" => ThemePreset::TokyoNight,
            _ => ThemePreset::PastelAura,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => "Pastel Aura",
            ThemePreset::PastelMint => "Pastel Mint Breeze",
            ThemePreset::PastelDusk => "Pastel Lavender Dusk",
            ThemePreset::ObsidianPrism => "Obsidian Prism",
            ThemePreset::ZaloClassic => "Zalo Classic",
            ThemePreset::WarmPaper => "Warm Paper",
            ThemePreset::NordicSlate => "Nordic Slate",
            ThemePreset::TerminalMatrix => "Terminal Matrix",
            ThemePreset::TokyoNight => "Tokyo Night",
        }
    }

    pub const fn tagline(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => {
                "Gradient pastel oải hương - hoa hồng - mây trời dịu sáng (Mặc định)"
            }
            ThemePreset::PastelMint => "Bạc hà ngọc bích & mây xanh dịu mát thanh thoát",
            ThemePreset::PastelDusk => "Hoàng hôn tím oải hương tối êm dịu & ánh trăng sáng rõ",
            ThemePreset::ObsidianPrism => "Antigravity tối sâu + viền quang phổ sắc nét",
            ThemePreset::ZaloClassic => "Sáng hiện đại với thanh xanh dương quen thuộc",
            ThemePreset::WarmPaper => "Giấy ấm biên tập đọc lâu không mỏi mắt",
            ThemePreset::NordicSlate => "Xám Bắc Âu dịu mắt, bong bóng bo tròn lớn",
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
            .unwrap_or(ThemePreset::PastelAura)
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

    pub fn spec(self) -> ThemeSpec {
        match self {
            ThemePreset::PastelAura => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(234, 233, 252),
                rail_grad: [
                    Color32::from_rgb(227, 232, 255),
                    Color32::from_rgb(239, 232, 251),
                    Color32::from_rgb(252, 235, 245),
                ],
                rail_icon_fg: Color32::from_rgb(47, 53, 84),
                rail_icon_hover_bg: Color32::from_rgb(219, 221, 249),
                rail_icon_active_bg: Color32::from_rgb(89, 78, 208),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(248, 247, 253),
                sidebar_item_hover: Color32::from_rgb(238, 235, 250),
                sidebar_item_selected: Color32::from_rgb(229, 226, 250),
                sidebar_selected_bar: Color32::from_rgb(89, 78, 208),
                sidebar_sel_grad: [
                    Color32::from_rgb(226, 229, 254),
                    Color32::from_rgb(241, 229, 251),
                ],
                chat_bg: Color32::from_rgb(242, 241, 252),
                chat_bg_grad: [
                    Color32::from_rgb(236, 240, 255),
                    Color32::from_rgb(247, 238, 249),
                    Color32::from_rgb(234, 245, 255),
                ],
                header_bg: Color32::from_rgb(250, 249, 254),
                composer_bg: Color32::from_rgb(253, 252, 255),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(241, 239, 250),
                border: Color32::from_rgb(220, 216, 238),
                surface_glass: Color32::from_rgba_unmultiplied(252, 250, 255, 240),
                shadow_color: Color32::from_rgba_unmultiplied(72, 62, 130, 22),
                text_primary: Color32::from_rgb(30, 36, 54),
                text_muted: Color32::from_rgb(85, 96, 122),
                accent: Color32::from_rgb(72, 62, 186),
                accent_grad: [
                    Color32::from_rgb(87, 76, 210),
                    Color32::from_rgb(131, 74, 201),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(225, 222, 253),
                self_bubble_grad: [
                    Color32::from_rgb(215, 222, 254),
                    Color32::from_rgb(229, 215, 252),
                    Color32::from_rgb(245, 217, 239),
                ],
                self_bubble_border: Color32::from_rgb(196, 190, 235),
                self_bubble_text: Color32::from_rgb(30, 36, 54),
                self_bubble_meta: Color32::from_rgb(71, 80, 110),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(221, 217, 238),
                peer_bubble_text: Color32::from_rgb(30, 36, 54),
                peer_bubble_meta: Color32::from_rgb(85, 96, 122),
                quote_bg: Color32::from_rgb(236, 233, 250),
                quote_bar: Color32::from_rgb(108, 92, 231),
                badge_bg: Color32::from_rgb(205, 53, 108),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(13, 124, 95),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(195, 30, 74),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 14,
            },
            ThemePreset::PastelMint => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(224, 242, 243),
                rail_grad: [
                    Color32::from_rgb(216, 244, 234),
                    Color32::from_rgb(224, 241, 251),
                    Color32::from_rgb(234, 235, 251),
                ],
                rail_icon_fg: Color32::from_rgb(27, 67, 62),
                rail_icon_hover_bg: Color32::from_rgb(203, 235, 224),
                rail_icon_active_bg: Color32::from_rgb(15, 118, 110),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(245, 251, 249),
                sidebar_item_hover: Color32::from_rgb(231, 244, 239),
                sidebar_item_selected: Color32::from_rgb(217, 239, 231),
                sidebar_selected_bar: Color32::from_rgb(13, 116, 107),
                sidebar_sel_grad: [
                    Color32::from_rgb(212, 240, 231),
                    Color32::from_rgb(223, 237, 249),
                ],
                chat_bg: Color32::from_rgb(238, 248, 245),
                chat_bg_grad: [
                    Color32::from_rgb(231, 247, 241),
                    Color32::from_rgb(236, 244, 252),
                    Color32::from_rgb(241, 239, 251),
                ],
                header_bg: Color32::from_rgb(248, 252, 251),
                composer_bg: Color32::from_rgb(252, 254, 253),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(235, 244, 241),
                border: Color32::from_rgb(207, 229, 221),
                surface_glass: Color32::from_rgba_unmultiplied(250, 254, 252, 240),
                shadow_color: Color32::from_rgba_unmultiplied(20, 90, 82, 20),
                text_primary: Color32::from_rgb(19, 43, 39),
                text_muted: Color32::from_rgb(65, 94, 89),
                accent: Color32::from_rgb(10, 102, 94),
                accent_grad: [
                    Color32::from_rgb(13, 116, 107),
                    Color32::from_rgb(24, 108, 142),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(214, 235, 250),
                self_bubble_grad: [
                    Color32::from_rgb(207, 240, 228),
                    Color32::from_rgb(214, 235, 250),
                    Color32::from_rgb(227, 228, 250),
                ],
                self_bubble_border: Color32::from_rgb(168, 216, 201),
                self_bubble_text: Color32::from_rgb(19, 43, 39),
                self_bubble_meta: Color32::from_rgb(56, 90, 84),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(210, 230, 223),
                peer_bubble_text: Color32::from_rgb(19, 43, 39),
                peer_bubble_meta: Color32::from_rgb(65, 94, 89),
                quote_bg: Color32::from_rgb(227, 242, 236),
                quote_bar: Color32::from_rgb(13, 116, 107),
                badge_bg: Color32::from_rgb(15, 118, 110),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(13, 116, 107),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(190, 18, 60),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 14,
            },
            ThemePreset::PastelDusk => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(31, 29, 52),
                rail_grad: [
                    Color32::from_rgb(26, 25, 46),
                    Color32::from_rgb(36, 30, 58),
                    Color32::from_rgb(28, 37, 61),
                ],
                rail_icon_fg: Color32::from_rgb(201, 204, 230),
                rail_icon_hover_bg: Color32::from_rgb(45, 42, 74),
                rail_icon_active_bg: Color32::from_rgb(74, 63, 122),
                rail_icon_active_fg: Color32::from_rgb(243, 239, 255),
                sidebar_bg: Color32::from_rgb(27, 27, 48),
                sidebar_item_hover: Color32::from_rgb(37, 36, 62),
                sidebar_item_selected: Color32::from_rgb(47, 43, 77),
                sidebar_selected_bar: Color32::from_rgb(184, 172, 255),
                sidebar_sel_grad: [
                    Color32::from_rgb(47, 43, 77),
                    Color32::from_rgb(57, 46, 84),
                ],
                chat_bg: Color32::from_rgb(21, 21, 38),
                chat_bg_grad: [
                    Color32::from_rgb(20, 20, 37),
                    Color32::from_rgb(29, 25, 50),
                    Color32::from_rgb(22, 31, 51),
                ],
                header_bg: Color32::from_rgb(28, 27, 48),
                composer_bg: Color32::from_rgb(30, 29, 51),
                card_bg: Color32::from_rgb(36, 35, 60),
                input_bg: Color32::from_rgb(23, 23, 42),
                border: Color32::from_rgb(57, 55, 92),
                surface_glass: Color32::from_rgba_unmultiplied(30, 29, 52, 238),
                shadow_color: Color32::from_rgba_unmultiplied(8, 6, 20, 85),
                text_primary: Color32::from_rgb(236, 238, 248),
                text_muted: Color32::from_rgb(171, 175, 204),
                accent: Color32::from_rgb(182, 170, 255),
                accent_grad: [
                    Color32::from_rgb(182, 170, 255),
                    Color32::from_rgb(226, 169, 229),
                ],
                accent_fg: Color32::from_rgb(24, 22, 44),
                self_bubble_bg: Color32::from_rgb(61, 48, 96),
                self_bubble_grad: [
                    Color32::from_rgb(53, 45, 91),
                    Color32::from_rgb(69, 50, 99),
                    Color32::from_rgb(44, 57, 100),
                ],
                self_bubble_border: Color32::from_rgb(112, 96, 166),
                self_bubble_text: Color32::from_rgb(244, 244, 252),
                self_bubble_meta: Color32::from_rgb(199, 192, 232),
                peer_bubble_bg: Color32::from_rgb(36, 35, 60),
                peer_bubble_border: Color32::from_rgb(63, 60, 98),
                peer_bubble_text: Color32::from_rgb(236, 238, 248),
                peer_bubble_meta: Color32::from_rgb(171, 175, 204),
                quote_bg: Color32::from_rgb(49, 46, 80),
                quote_bar: Color32::from_rgb(182, 170, 255),
                badge_bg: Color32::from_rgb(235, 148, 188),
                badge_fg: Color32::from_rgb(24, 22, 44),
                online_dot: Color32::from_rgb(118, 228, 196),
                warn_fg: Color32::from_rgb(247, 196, 122),
                error_fg: Color32::from_rgb(251, 146, 166),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 14,
            },
            ThemePreset::ObsidianPrism => ThemeSpec {
                is_dark: true,
                has_prism_accents: true,
                has_gradients: true,
                rail_bg: Color32::from_rgb(8, 10, 15),
                rail_grad: [
                    Color32::from_rgb(7, 9, 15),
                    Color32::from_rgb(10, 14, 24),
                    Color32::from_rgb(8, 11, 18),
                ],
                rail_icon_fg: Color32::from_rgb(203, 213, 225),
                rail_icon_hover_bg: Color32::from_rgb(24, 32, 48),
                rail_icon_active_bg: Color32::from_rgb(22, 42, 70),
                rail_icon_active_fg: Color32::from_rgb(56, 189, 248),
                sidebar_bg: Color32::from_rgb(13, 16, 23),
                sidebar_item_hover: Color32::from_rgb(20, 26, 39),
                sidebar_item_selected: Color32::from_rgb(22, 33, 54),
                sidebar_selected_bar: Color32::from_rgb(56, 189, 248),
                sidebar_sel_grad: [
                    Color32::from_rgb(20, 32, 54),
                    Color32::from_rgb(25, 36, 62),
                ],
                chat_bg: Color32::from_rgb(7, 9, 14),
                chat_bg_grad: [
                    Color32::from_rgb(7, 9, 15),
                    Color32::from_rgb(10, 14, 25),
                    Color32::from_rgb(7, 11, 19),
                ],
                header_bg: Color32::from_rgb(12, 16, 24),
                composer_bg: Color32::from_rgb(11, 15, 23),
                card_bg: Color32::from_rgb(18, 23, 35),
                input_bg: Color32::from_rgb(9, 12, 19),
                border: Color32::from_rgb(31, 39, 55),
                surface_glass: Color32::from_rgba_unmultiplied(12, 16, 24, 240),
                shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 70),
                text_primary: Color32::from_rgb(241, 245, 249),
                text_muted: Color32::from_rgb(148, 163, 184),
                accent: Color32::from_rgb(56, 189, 248),
                accent_grad: [
                    Color32::from_rgb(56, 189, 248),
                    Color32::from_rgb(79, 148, 248),
                ],
                accent_fg: Color32::from_rgb(6, 12, 20),
                self_bubble_bg: Color32::from_rgb(19, 35, 63),
                self_bubble_grad: [
                    Color32::from_rgb(17, 33, 60),
                    Color32::from_rgb(22, 41, 74),
                    Color32::from_rgb(19, 35, 66),
                ],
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
                has_gradients: true,
                rail_bg: Color32::from_rgb(0, 104, 255),
                rail_grad: [
                    Color32::from_rgb(0, 98, 245),
                    Color32::from_rgb(4, 106, 255),
                    Color32::from_rgb(0, 82, 204),
                ],
                rail_icon_fg: Color32::WHITE,
                rail_icon_hover_bg: Color32::from_rgb(26, 122, 255),
                rail_icon_active_bg: Color32::from_rgb(0, 82, 204),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::WHITE,
                sidebar_item_hover: Color32::from_rgb(243, 246, 251),
                sidebar_item_selected: Color32::from_rgb(229, 239, 255),
                sidebar_selected_bar: Color32::from_rgb(0, 104, 255),
                sidebar_sel_grad: [
                    Color32::from_rgb(227, 238, 255),
                    Color32::from_rgb(236, 244, 255),
                ],
                chat_bg: Color32::from_rgb(235, 240, 247),
                chat_bg_grad: [
                    Color32::from_rgb(234, 240, 249),
                    Color32::from_rgb(239, 244, 252),
                    Color32::from_rgb(232, 239, 248),
                ],
                header_bg: Color32::WHITE,
                composer_bg: Color32::WHITE,
                card_bg: Color32::from_rgb(245, 248, 253),
                input_bg: Color32::from_rgb(242, 245, 250),
                border: Color32::from_rgb(220, 226, 235),
                surface_glass: Color32::from_rgba_unmultiplied(255, 255, 255, 242),
                shadow_color: Color32::from_rgba_unmultiplied(15, 35, 75, 20),
                text_primary: Color32::from_rgb(24, 30, 41),
                text_muted: Color32::from_rgb(94, 104, 120),
                accent: Color32::from_rgb(0, 96, 235),
                accent_grad: [
                    Color32::from_rgb(0, 92, 230),
                    Color32::from_rgb(0, 104, 255),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(229, 239, 255),
                self_bubble_grad: [
                    Color32::from_rgb(225, 237, 255),
                    Color32::from_rgb(232, 242, 255),
                    Color32::from_rgb(219, 234, 255),
                ],
                self_bubble_border: Color32::from_rgb(198, 219, 252),
                self_bubble_text: Color32::from_rgb(24, 30, 41),
                self_bubble_meta: Color32::from_rgb(82, 96, 118),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(226, 232, 240),
                peer_bubble_text: Color32::from_rgb(24, 30, 41),
                peer_bubble_meta: Color32::from_rgb(94, 104, 120),
                quote_bg: Color32::from_rgb(219, 232, 252),
                quote_bar: Color32::from_rgb(0, 104, 255),
                badge_bg: Color32::from_rgb(214, 42, 42),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(12, 118, 52),
                warn_fg: Color32::from_rgb(180, 90, 6),
                error_fg: Color32::from_rgb(200, 32, 32),
                window_radius: 10,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::WarmPaper => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(43, 36, 30),
                rail_grad: [
                    Color32::from_rgb(47, 39, 32),
                    Color32::from_rgb(41, 34, 28),
                    Color32::from_rgb(35, 29, 24),
                ],
                rail_icon_fg: Color32::from_rgb(232, 224, 210),
                rail_icon_hover_bg: Color32::from_rgb(62, 52, 43),
                rail_icon_active_bg: Color32::from_rgb(27, 107, 86),
                rail_icon_active_fg: Color32::from_rgb(250, 247, 240),
                sidebar_bg: Color32::from_rgb(236, 229, 216),
                sidebar_item_hover: Color32::from_rgb(228, 219, 203),
                sidebar_item_selected: Color32::from_rgb(216, 228, 220),
                sidebar_selected_bar: Color32::from_rgb(27, 107, 86),
                sidebar_sel_grad: [
                    Color32::from_rgb(212, 227, 218),
                    Color32::from_rgb(222, 232, 223),
                ],
                chat_bg: Color32::from_rgb(245, 240, 230),
                chat_bg_grad: [
                    Color32::from_rgb(247, 242, 232),
                    Color32::from_rgb(244, 238, 227),
                    Color32::from_rgb(240, 234, 221),
                ],
                header_bg: Color32::from_rgb(250, 247, 240),
                composer_bg: Color32::from_rgb(250, 247, 240),
                card_bg: Color32::from_rgb(252, 250, 245),
                input_bg: Color32::from_rgb(243, 238, 228),
                border: Color32::from_rgb(212, 203, 187),
                surface_glass: Color32::from_rgba_unmultiplied(250, 247, 240, 242),
                shadow_color: Color32::from_rgba_unmultiplied(55, 42, 26, 22),
                text_primary: Color32::from_rgb(44, 37, 30),
                text_muted: Color32::from_rgb(104, 93, 80),
                accent: Color32::from_rgb(24, 102, 82),
                accent_grad: [
                    Color32::from_rgb(27, 107, 86),
                    Color32::from_rgb(34, 122, 98),
                ],
                accent_fg: Color32::from_rgb(250, 247, 240),
                self_bubble_bg: Color32::from_rgb(220, 236, 230),
                self_bubble_grad: [
                    Color32::from_rgb(221, 237, 230),
                    Color32::from_rgb(216, 233, 226),
                    Color32::from_rgb(227, 239, 231),
                ],
                self_bubble_border: Color32::from_rgb(176, 210, 197),
                self_bubble_text: Color32::from_rgb(26, 46, 39),
                self_bubble_meta: Color32::from_rgb(68, 98, 88),
                peer_bubble_bg: Color32::from_rgb(252, 250, 245),
                peer_bubble_border: Color32::from_rgb(214, 205, 189),
                peer_bubble_text: Color32::from_rgb(44, 37, 30),
                peer_bubble_meta: Color32::from_rgb(104, 93, 80),
                quote_bg: Color32::from_rgb(230, 222, 208),
                quote_bar: Color32::from_rgb(180, 83, 9),
                badge_bg: Color32::from_rgb(180, 83, 9),
                badge_fg: Color32::from_rgb(252, 250, 245),
                online_dot: Color32::from_rgb(24, 102, 82),
                warn_fg: Color32::from_rgb(172, 78, 8),
                error_fg: Color32::from_rgb(185, 28, 28),
                window_radius: 10,
                card_radius: 8,
                widget_radius: 6,
                bubble_radius: 10,
            },
            ThemePreset::NordicSlate => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(24, 28, 34),
                rail_grad: [
                    Color32::from_rgb(22, 26, 32),
                    Color32::from_rgb(24, 28, 34),
                    Color32::from_rgb(28, 33, 42),
                ],
                rail_icon_fg: Color32::from_rgb(173, 186, 199),
                rail_icon_hover_bg: Color32::from_rgb(38, 44, 54),
                rail_icon_active_bg: Color32::from_rgb(45, 59, 78),
                rail_icon_active_fg: Color32::from_rgb(134, 198, 255),
                sidebar_bg: Color32::from_rgb(34, 39, 46),
                sidebar_item_hover: Color32::from_rgb(41, 47, 56),
                sidebar_item_selected: Color32::from_rgb(44, 56, 74),
                sidebar_selected_bar: Color32::from_rgb(134, 198, 255),
                sidebar_sel_grad: [
                    Color32::from_rgb(42, 54, 72),
                    Color32::from_rgb(48, 60, 80),
                ],
                chat_bg: Color32::from_rgb(28, 33, 40),
                chat_bg_grad: [
                    Color32::from_rgb(26, 31, 38),
                    Color32::from_rgb(29, 34, 42),
                    Color32::from_rgb(32, 38, 47),
                ],
                header_bg: Color32::from_rgb(34, 39, 46),
                composer_bg: Color32::from_rgb(34, 39, 46),
                card_bg: Color32::from_rgb(45, 51, 59),
                input_bg: Color32::from_rgb(28, 33, 40),
                border: Color32::from_rgb(68, 76, 86),
                surface_glass: Color32::from_rgba_unmultiplied(34, 39, 46, 238),
                shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 65),
                text_primary: Color32::from_rgb(205, 217, 229),
                text_muted: Color32::from_rgb(139, 148, 158),
                accent: Color32::from_rgb(134, 198, 255),
                accent_grad: [
                    Color32::from_rgb(134, 198, 255),
                    Color32::from_rgb(154, 184, 255),
                ],
                accent_fg: Color32::from_rgb(16, 22, 30),
                self_bubble_bg: Color32::from_rgb(33, 56, 86),
                self_bubble_grad: [
                    Color32::from_rgb(31, 53, 82),
                    Color32::from_rgb(35, 59, 90),
                    Color32::from_rgb(39, 54, 88),
                ],
                self_bubble_border: Color32::from_rgb(66, 106, 152),
                self_bubble_text: Color32::from_rgb(230, 238, 248),
                self_bubble_meta: Color32::from_rgb(174, 194, 218),
                peer_bubble_bg: Color32::from_rgb(45, 51, 59),
                peer_bubble_border: Color32::from_rgb(68, 76, 86),
                peer_bubble_text: Color32::from_rgb(205, 217, 229),
                peer_bubble_meta: Color32::from_rgb(139, 148, 158),
                quote_bg: Color32::from_rgb(54, 62, 74),
                quote_bar: Color32::from_rgb(134, 198, 255),
                badge_bg: Color32::from_rgb(134, 198, 255),
                badge_fg: Color32::from_rgb(20, 24, 31),
                online_dot: Color32::from_rgb(63, 185, 80),
                warn_fg: Color32::from_rgb(210, 153, 34),
                error_fg: Color32::from_rgb(255, 118, 114),
                window_radius: 12,
                card_radius: 14,
                widget_radius: 9,
                bubble_radius: 14,
            },
            ThemePreset::TerminalMatrix => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: false,
                rail_bg: Color32::from_rgb(5, 8, 6),
                rail_grad: [
                    Color32::from_rgb(5, 8, 6),
                    Color32::from_rgb(5, 8, 6),
                    Color32::from_rgb(5, 8, 6),
                ],
                rail_icon_fg: Color32::from_rgb(134, 239, 172),
                rail_icon_hover_bg: Color32::from_rgb(16, 36, 23),
                rail_icon_active_bg: Color32::from_rgb(20, 56, 34),
                rail_icon_active_fg: Color32::from_rgb(74, 222, 128),
                sidebar_bg: Color32::from_rgb(11, 18, 13),
                sidebar_item_hover: Color32::from_rgb(16, 29, 20),
                sidebar_item_selected: Color32::from_rgb(17, 41, 27),
                sidebar_selected_bar: Color32::from_rgb(34, 197, 94),
                sidebar_sel_grad: [
                    Color32::from_rgb(17, 41, 27),
                    Color32::from_rgb(17, 41, 27),
                ],
                chat_bg: Color32::from_rgb(6, 10, 7),
                chat_bg_grad: [
                    Color32::from_rgb(6, 10, 7),
                    Color32::from_rgb(6, 10, 7),
                    Color32::from_rgb(6, 10, 7),
                ],
                header_bg: Color32::from_rgb(10, 16, 12),
                composer_bg: Color32::from_rgb(10, 16, 12),
                card_bg: Color32::from_rgb(14, 24, 17),
                input_bg: Color32::from_rgb(7, 12, 9),
                border: Color32::from_rgb(31, 66, 44),
                surface_glass: Color32::from_rgb(10, 16, 12),
                shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 0),
                text_primary: Color32::from_rgb(220, 252, 231),
                text_muted: Color32::from_rgb(110, 178, 135),
                accent: Color32::from_rgb(34, 197, 94),
                accent_grad: [
                    Color32::from_rgb(34, 197, 94),
                    Color32::from_rgb(34, 197, 94),
                ],
                accent_fg: Color32::from_rgb(5, 14, 8),
                self_bubble_bg: Color32::from_rgb(15, 38, 23),
                self_bubble_grad: [
                    Color32::from_rgb(15, 38, 23),
                    Color32::from_rgb(15, 38, 23),
                    Color32::from_rgb(15, 38, 23),
                ],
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
                has_gradients: true,
                rail_bg: Color32::from_rgb(22, 22, 30),
                rail_grad: [
                    Color32::from_rgb(20, 20, 28),
                    Color32::from_rgb(22, 22, 30),
                    Color32::from_rgb(27, 26, 40),
                ],
                rail_icon_fg: Color32::from_rgb(169, 177, 214),
                rail_icon_hover_bg: Color32::from_rgb(36, 40, 59),
                rail_icon_active_bg: Color32::from_rgb(38, 47, 82),
                rail_icon_active_fg: Color32::from_rgb(122, 162, 247),
                sidebar_bg: Color32::from_rgb(26, 27, 38),
                sidebar_item_hover: Color32::from_rgb(34, 37, 54),
                sidebar_item_selected: Color32::from_rgb(40, 46, 72),
                sidebar_selected_bar: Color32::from_rgb(122, 162, 247),
                sidebar_sel_grad: [
                    Color32::from_rgb(38, 44, 70),
                    Color32::from_rgb(47, 50, 80),
                ],
                chat_bg: Color32::from_rgb(19, 20, 28),
                chat_bg_grad: [
                    Color32::from_rgb(18, 19, 27),
                    Color32::from_rgb(21, 22, 33),
                    Color32::from_rgb(24, 23, 37),
                ],
                header_bg: Color32::from_rgb(26, 27, 38),
                composer_bg: Color32::from_rgb(26, 27, 38),
                card_bg: Color32::from_rgb(36, 40, 59),
                input_bg: Color32::from_rgb(20, 22, 31),
                border: Color32::from_rgb(52, 59, 88),
                surface_glass: Color32::from_rgba_unmultiplied(26, 27, 38, 238),
                shadow_color: Color32::from_rgba_unmultiplied(8, 8, 18, 80),
                text_primary: Color32::from_rgb(192, 202, 245),
                text_muted: Color32::from_rgb(138, 150, 192),
                accent: Color32::from_rgb(122, 162, 247),
                accent_grad: [
                    Color32::from_rgb(122, 162, 247),
                    Color32::from_rgb(165, 146, 247),
                ],
                accent_fg: Color32::from_rgb(22, 22, 30),
                self_bubble_bg: Color32::from_rgb(37, 46, 80),
                self_bubble_grad: [
                    Color32::from_rgb(36, 45, 78),
                    Color32::from_rgb(42, 50, 86),
                    Color32::from_rgb(48, 47, 88),
                ],
                self_bubble_border: Color32::from_rgb(90, 120, 198),
                self_bubble_text: Color32::from_rgb(220, 228, 255),
                self_bubble_meta: Color32::from_rgb(154, 174, 232),
                peer_bubble_bg: Color32::from_rgb(36, 40, 59),
                peer_bubble_border: Color32::from_rgb(56, 63, 94),
                peer_bubble_text: Color32::from_rgb(192, 202, 245),
                peer_bubble_meta: Color32::from_rgb(138, 150, 192),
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
    pub has_gradients: bool,
    pub rail_bg: Color32,
    pub rail_grad: [Color32; 3],
    pub rail_icon_fg: Color32,
    pub rail_icon_hover_bg: Color32,
    pub rail_icon_active_bg: Color32,
    pub rail_icon_active_fg: Color32,
    pub sidebar_bg: Color32,
    pub sidebar_item_hover: Color32,
    pub sidebar_item_selected: Color32,
    pub sidebar_selected_bar: Color32,
    pub sidebar_sel_grad: [Color32; 2],
    pub chat_bg: Color32,
    pub chat_bg_grad: [Color32; 3],
    pub header_bg: Color32,
    pub composer_bg: Color32,
    pub card_bg: Color32,
    pub input_bg: Color32,
    pub border: Color32,
    pub surface_glass: Color32,
    pub shadow_color: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_grad: [Color32; 2],
    pub accent_fg: Color32,
    pub self_bubble_bg: Color32,
    pub self_bubble_grad: [Color32; 3],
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

impl ThemeSpec {
    #[inline]
    pub const fn rail_stops(&self) -> [(f32, Color32); 3] {
        [
            (0.0, self.rail_grad[0]),
            (0.5, self.rail_grad[1]),
            (1.0, self.rail_grad[2]),
        ]
    }

    #[inline]
    pub const fn chat_bg_stops(&self) -> [(f32, Color32); 3] {
        [
            (0.0, self.chat_bg_grad[0]),
            (0.5, self.chat_bg_grad[1]),
            (1.0, self.chat_bg_grad[2]),
        ]
    }

    #[inline]
    pub const fn self_bubble_stops(&self) -> [(f32, Color32); 3] {
        [
            (0.0, self.self_bubble_grad[0]),
            (0.5, self.self_bubble_grad[1]),
            (1.0, self.self_bubble_grad[2]),
        ]
    }

    #[inline]
    pub const fn accent_stops(&self) -> [(f32, Color32); 2] {
        [(0.0, self.accent_grad[0]), (1.0, self.accent_grad[1])]
    }

    #[inline]
    pub const fn sidebar_sel_stops(&self) -> [(f32, Color32); 2] {
        [
            (0.0, self.sidebar_sel_grad[0]),
            (1.0, self.sidebar_sel_grad[1]),
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GradientAxis {
    Vertical,
    Horizontal,
    Diagonal,
}

#[inline]
fn gradient_t(pos: Pos2, rect: Rect, axis: GradientAxis) -> f32 {
    let w = rect.width().max(1e-4);
    let h = rect.height().max(1e-4);
    let nx = ((pos.x - rect.left()) / w).clamp(0.0, 1.0);
    let ny = ((pos.y - rect.top()) / h).clamp(0.0, 1.0);
    match axis {
        GradientAxis::Vertical => ny,
        GradientAxis::Horizontal => nx,
        GradientAxis::Diagonal => (nx * 0.58 + ny * 0.42).clamp(0.0, 1.0),
    }
}

/// Samples a multi-stop color gradient at normalized position `t` in `[0.0, 1.0]`.
pub fn sample_gradient(stops: &[(f32, Color32)], t: f32) -> Color32 {
    if stops.is_empty() {
        return Color32::TRANSPARENT;
    }
    if stops.len() == 1 {
        return stops[0].1;
    }
    let t = t.clamp(0.0, 1.0);
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for win in stops.windows(2) {
        let (t0, c0) = win[0];
        let (t1, c1) = win[1];
        if t <= t1 {
            let span = (t1 - t0).abs();
            if span <= 1e-6 {
                return c1;
            }
            let u = ((t - t0) / span).clamp(0.0, 1.0);
            let lerp = |a: u8, b: u8| -> u8 {
                ((a as f32) + ((b as f32) - (a as f32)) * u)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            return Color32::from_rgba_premultiplied(
                lerp(c0.r(), c1.r()),
                lerp(c0.g(), c1.g()),
                lerp(c0.b(), c1.b()),
                lerp(c0.a(), c1.a()),
            );
        }
    }
    stops[stops.len() - 1].1
}

/// Builds a linear gradient GPU triangle mesh covering `rect`.
pub fn linear_gradient_mesh(rect: Rect, stops: &[(f32, Color32)], axis: GradientAxis) -> Option<Mesh> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 || stops.is_empty() {
        return None;
    }
    let mut mesh = Mesh::default();
    match axis {
        GradientAxis::Vertical => {
            let mut ts: Vec<f32> = Vec::with_capacity(stops.len() + 2);
            ts.push(0.0);
            for &(s, _) in stops {
                let s = s.clamp(0.0, 1.0);
                if ts.last().is_none_or(|&prev| (s - prev).abs() > 1e-4) {
                    ts.push(s);
                }
            }
            if ts.last().is_none_or(|&prev| (1.0 - prev).abs() > 1e-4) {
                ts.push(1.0);
            }
            for &t in &ts {
                let y = rect.top() + rect.height() * t;
                let col = sample_gradient(stops, t);
                mesh.colored_vertex(Pos2::new(rect.left(), y), col);
                mesh.colored_vertex(Pos2::new(rect.right(), y), col);
            }
            for row in 0..ts.len().saturating_sub(1) {
                let i = (row * 2) as u32;
                mesh.add_triangle(i, i + 1, i + 2);
                mesh.add_triangle(i + 1, i + 3, i + 2);
            }
        }
        GradientAxis::Horizontal => {
            let mut ts: Vec<f32> = Vec::with_capacity(stops.len() + 2);
            ts.push(0.0);
            for &(s, _) in stops {
                let s = s.clamp(0.0, 1.0);
                if ts.last().is_none_or(|&prev| (s - prev).abs() > 1e-4) {
                    ts.push(s);
                }
            }
            if ts.last().is_none_or(|&prev| (1.0 - prev).abs() > 1e-4) {
                ts.push(1.0);
            }
            for &t in &ts {
                let x = rect.left() + rect.width() * t;
                let col = sample_gradient(stops, t);
                mesh.colored_vertex(Pos2::new(x, rect.top()), col);
                mesh.colored_vertex(Pos2::new(x, rect.bottom()), col);
            }
            for col_idx in 0..ts.len().saturating_sub(1) {
                let i = (col_idx * 2) as u32;
                mesh.add_triangle(i, i + 2, i + 1);
                mesh.add_triangle(i + 2, i + 3, i + 1);
            }
        }
        GradientAxis::Diagonal => {
            const N: usize = 8;
            for gy in 0..=N {
                let fy = gy as f32 / N as f32;
                let y = rect.top() + rect.height() * fy;
                for gx in 0..=N {
                    let fx = gx as f32 / N as f32;
                    let x = rect.left() + rect.width() * fx;
                    let p = Pos2::new(x, y);
                    let col = sample_gradient(stops, gradient_t(p, rect, GradientAxis::Diagonal));
                    mesh.colored_vertex(p, col);
                }
            }
            let stride = (N + 1) as u32;
            for gy in 0..N as u32 {
                for gx in 0..N as u32 {
                    let i00 = gy * stride + gx;
                    let i10 = i00 + 1;
                    let i01 = i00 + stride;
                    let i11 = i01 + 1;
                    mesh.add_triangle(i00, i10, i01);
                    mesh.add_triangle(i10, i11, i01);
                }
            }
        }
    }
    Some(mesh)
}

/// Paints a smooth multi-stop GPU linear gradient across `rect`.
pub fn paint_linear_gradient(
    painter: &Painter,
    rect: Rect,
    stops: &[(f32, Color32)],
    axis: GradientAxis,
) {
    if let Some(mesh) = linear_gradient_mesh(rect, stops, axis) {
        painter.add(Shape::mesh(mesh));
    }
}

fn clamp_corner_radii(rect: Rect, radius: CornerRadius) -> [f32; 4] {
    let w = rect.width().max(0.0);
    let h = rect.height().max(0.0);
    let mut nw = radius.nw as f32;
    let mut ne = radius.ne as f32;
    let mut sw = radius.sw as f32;
    let mut se = radius.se as f32;
    let mut scale = 1.0_f32;
    if nw + ne > w && (nw + ne) > 0.0 {
        scale = scale.min(w / (nw + ne));
    }
    if sw + se > w && (sw + se) > 0.0 {
        scale = scale.min(w / (sw + se));
    }
    if nw + sw > h && (nw + sw) > 0.0 {
        scale = scale.min(h / (nw + sw));
    }
    if ne + se > h && (ne + se) > 0.0 {
        scale = scale.min(h / (ne + se));
    }
    scale = scale.clamp(0.0, 1.0);
    nw *= scale;
    ne *= scale;
    sw *= scale;
    se *= scale;
    [nw, ne, se, sw]
}

/// Builds a rounded-rectangle gradient mesh with an interior 5×5 grid, edge strips, and 8-segment corner fans.
pub fn rounded_gradient_mesh(
    rect: Rect,
    radius: CornerRadius,
    stops: &[(f32, Color32)],
    axis: GradientAxis,
) -> Option<Mesh> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 || stops.is_empty() {
        return None;
    }
    let [nw, ne, se, sw] = clamp_corner_radii(rect, radius);
    if nw == 0.0 && ne == 0.0 && se == 0.0 && sw == 0.0 {
        return linear_gradient_mesh(rect, stops, axis);
    }

    let r_left = nw.max(sw);
    let r_right = ne.max(se);
    let r_top = nw.max(ne);
    let r_bottom = sw.max(se);

    let ix0 = rect.left() + r_left;
    let ix1 = rect.right() - r_right;
    let iy0 = rect.top() + r_top;
    let iy1 = rect.bottom() - r_bottom;

    let mut mesh = Mesh::default();
    let push_v = |mesh: &mut Mesh, p: Pos2| -> u32 {
        let idx = mesh.vertices.len() as u32;
        let col = sample_gradient(stops, gradient_t(p, rect, axis));
        mesh.colored_vertex(p, col);
        idx
    };

    const SEG: usize = 8;
    const GRID: usize = 5;

    if ix1 - ix0 > 0.5 && iy1 - iy0 > 0.5 {
        // 1. Interior 5x5 grid (6x6 vertices)
        let mut grid_idx = [[0u32; GRID + 1]; GRID + 1];
        for (gy, row) in grid_idx.iter_mut().enumerate() {
            let fy = gy as f32 / GRID as f32;
            let y = iy0 + (iy1 - iy0) * fy;
            for (gx, cell) in row.iter_mut().enumerate() {
                let fx = gx as f32 / GRID as f32;
                let x = ix0 + (ix1 - ix0) * fx;
                *cell = push_v(&mut mesh, Pos2::new(x, y));
            }
        }
        for gy in 0..GRID {
            for gx in 0..GRID {
                let a = grid_idx[gy][gx];
                let b = grid_idx[gy][gx + 1];
                let c = grid_idx[gy + 1][gx];
                let d = grid_idx[gy + 1][gx + 1];
                mesh.add_triangle(a, b, c);
                mesh.add_triangle(b, d, c);
            }
        }

        // 2. Top and Bottom edge strips (aligned with interior grid X vertices)
        if r_top > 0.0 {
            let mut top_row = [0u32; GRID + 1];
            for (gx, cell) in top_row.iter_mut().enumerate() {
                let fx = gx as f32 / GRID as f32;
                let x = ix0 + (ix1 - ix0) * fx;
                *cell = push_v(&mut mesh, Pos2::new(x, rect.top()));
            }
            for gx in 0..GRID {
                mesh.add_triangle(top_row[gx], top_row[gx + 1], grid_idx[0][gx]);
                mesh.add_triangle(top_row[gx + 1], grid_idx[0][gx + 1], grid_idx[0][gx]);
            }
        }
        if r_bottom > 0.0 {
            let mut bot_row = [0u32; GRID + 1];
            for (gx, cell) in bot_row.iter_mut().enumerate() {
                let fx = gx as f32 / GRID as f32;
                let x = ix0 + (ix1 - ix0) * fx;
                *cell = push_v(&mut mesh, Pos2::new(x, rect.bottom()));
            }
            for gx in 0..GRID {
                mesh.add_triangle(grid_idx[GRID][gx], grid_idx[GRID][gx + 1], bot_row[gx]);
                mesh.add_triangle(grid_idx[GRID][gx + 1], bot_row[gx + 1], bot_row[gx]);
            }
        }

        // 3. Left and Right edge strips (aligned with interior grid Y vertices)
        if r_left > 0.0 {
            let mut left_col = [0u32; GRID + 1];
            for (gy, cell) in left_col.iter_mut().enumerate() {
                let fy = gy as f32 / GRID as f32;
                let y = iy0 + (iy1 - iy0) * fy;
                *cell = push_v(&mut mesh, Pos2::new(rect.left(), y));
            }
            for gy in 0..GRID {
                mesh.add_triangle(left_col[gy], grid_idx[gy][0], left_col[gy + 1]);
                mesh.add_triangle(grid_idx[gy][0], grid_idx[gy + 1][0], left_col[gy + 1]);
            }
        }
        if r_right > 0.0 {
            let mut right_col = [0u32; GRID + 1];
            for (gy, cell) in right_col.iter_mut().enumerate() {
                let fy = gy as f32 / GRID as f32;
                let y = iy0 + (iy1 - iy0) * fy;
                *cell = push_v(&mut mesh, Pos2::new(rect.right(), y));
            }
            for gy in 0..GRID {
                mesh.add_triangle(grid_idx[gy][GRID], right_col[gy], grid_idx[gy + 1][GRID]);
                mesh.add_triangle(right_col[gy], right_col[gy + 1], grid_idx[gy + 1][GRID]);
            }
        }

        // 4. Four quarter-circle corner fans (from respective inner corners, clockwise around perimeter)
        let push_corner_fan =
            |mesh: &mut Mesh, hub: u32, pts: &[Pos2]| {
                if pts.len() < 2 {
                    return;
                }
                let mut prev = push_v(mesh, pts[0]);
                for &pt in &pts[1..] {
                    let cur = push_v(mesh, pt);
                    mesh.add_triangle(hub, prev, cur);
                    prev = cur;
                }
            };

        let mut pts = Vec::with_capacity(SEG + 4);
        // NW corner: (rect.left(), iy0) -> arc -> (ix0, rect.top())
        if r_left > 0.0 || r_top > 0.0 {
            pts.clear();
            pts.push(Pos2::new(rect.left(), iy0));
            if nw > 0.0 {
                let cx = rect.left() + nw;
                let cy = rect.top() + nw;
                for s in 0..=SEG {
                    let a = std::f32::consts::PI + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                    pts.push(Pos2::new(cx + nw * a.cos(), cy + nw * a.sin()));
                }
            } else {
                pts.push(rect.left_top());
            }
            pts.push(Pos2::new(ix0, rect.top()));
            push_corner_fan(&mut mesh, grid_idx[0][0], &pts);
        }

        // NE corner: (ix1, rect.top()) -> arc -> (rect.right(), iy0)
        if r_right > 0.0 || r_top > 0.0 {
            pts.clear();
            pts.push(Pos2::new(ix1, rect.top()));
            if ne > 0.0 {
                let cx = rect.right() - ne;
                let cy = rect.top() + ne;
                for s in 0..=SEG {
                    let a = -std::f32::consts::FRAC_PI_2 + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                    pts.push(Pos2::new(cx + ne * a.cos(), cy + ne * a.sin()));
                }
            } else {
                pts.push(rect.right_top());
            }
            pts.push(Pos2::new(rect.right(), iy0));
            push_corner_fan(&mut mesh, grid_idx[0][GRID], &pts);
        }

        // SE corner: (rect.right(), iy1) -> arc -> (ix1, rect.bottom())
        if r_right > 0.0 || r_bottom > 0.0 {
            pts.clear();
            pts.push(Pos2::new(rect.right(), iy1));
            if se > 0.0 {
                let cx = rect.right() - se;
                let cy = rect.bottom() - se;
                for s in 0..=SEG {
                    let a = (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                    pts.push(Pos2::new(cx + se * a.cos(), cy + se * a.sin()));
                }
            } else {
                pts.push(rect.right_bottom());
            }
            pts.push(Pos2::new(ix1, rect.bottom()));
            push_corner_fan(&mut mesh, grid_idx[GRID][GRID], &pts);
        }

        // SW corner: (ix0, rect.bottom()) -> arc -> (rect.left(), iy1)
        if r_left > 0.0 || r_bottom > 0.0 {
            pts.clear();
            pts.push(Pos2::new(ix0, rect.bottom()));
            if sw > 0.0 {
                let cx = rect.left() + sw;
                let cy = rect.bottom() - sw;
                for s in 0..=SEG {
                    let a = std::f32::consts::FRAC_PI_2 + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                    pts.push(Pos2::new(cx + sw * a.cos(), cy + sw * a.sin()));
                }
            } else {
                pts.push(rect.left_bottom());
            }
            pts.push(Pos2::new(rect.left(), iy1));
            push_corner_fan(&mut mesh, grid_idx[GRID][0], &pts);
        }
    } else {
        // Compact/pill fallback: convex center fan around exact perimeter
        let center_idx = push_v(&mut mesh, rect.center());
        let mut ring: Vec<Pos2> = Vec::with_capacity((SEG + 2) * 4);

        // NW
        if nw > 0.0 {
            let cx = rect.left() + nw;
            let cy = rect.top() + nw;
            for s in 0..=SEG {
                let a = std::f32::consts::PI + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                ring.push(Pos2::new(cx + nw * a.cos(), cy + nw * a.sin()));
            }
        } else {
            ring.push(rect.left_top());
        }
        // NE
        if ne > 0.0 {
            let cx = rect.right() - ne;
            let cy = rect.top() + ne;
            for s in 0..=SEG {
                let a = -std::f32::consts::FRAC_PI_2 + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                ring.push(Pos2::new(cx + ne * a.cos(), cy + ne * a.sin()));
            }
        } else {
            ring.push(rect.right_top());
        }
        // SE
        if se > 0.0 {
            let cx = rect.right() - se;
            let cy = rect.bottom() - se;
            for s in 0..=SEG {
                let a = (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                ring.push(Pos2::new(cx + se * a.cos(), cy + se * a.sin()));
            }
        } else {
            ring.push(rect.right_bottom());
        }
        // SW
        if sw > 0.0 {
            let cx = rect.left() + sw;
            let cy = rect.bottom() - sw;
            for s in 0..=SEG {
                let a = std::f32::consts::FRAC_PI_2 + (std::f32::consts::FRAC_PI_2) * (s as f32 / SEG as f32);
                ring.push(Pos2::new(cx + sw * a.cos(), cy + sw * a.sin()));
            }
        } else {
            ring.push(rect.left_bottom());
        }

        let ring_idx: Vec<u32> = ring.into_iter().map(|p| push_v(&mut mesh, p)).collect();
        for i in 0..ring_idx.len() {
            let next = (i + 1) % ring_idx.len();
            mesh.add_triangle(center_idx, ring_idx[i], ring_idx[next]);
        }
    }

    Some(mesh)
}

/// Returns shapes for a rounded gradient surface plus optional crisp perimeter stroke.
pub fn rounded_gradient_shapes(
    rect: Rect,
    radius: CornerRadius,
    stops: &[(f32, Color32)],
    axis: GradientAxis,
    stroke: Option<Stroke>,
) -> Vec<Shape> {
    let mut shapes = Vec::with_capacity(2);
    if let Some(mesh) = rounded_gradient_mesh(rect, radius, stops, axis) {
        shapes.push(Shape::mesh(mesh));
        if let Some(s) = stroke {
            if s.width > 0.0 && s.color != Color32::TRANSPARENT {
                shapes.push(Shape::rect_stroke(rect, radius, s, StrokeKind::Inside));
            }
        } else {
            let mid = sample_gradient(stops, 0.5);
            let aa = Color32::from_rgba_unmultiplied(mid.r(), mid.g(), mid.b(), 140);
            shapes.push(Shape::rect_stroke(
                rect,
                radius,
                Stroke::new(0.75_f32, aa),
                StrokeKind::Inside,
            ));
        }
    }
    shapes
}

/// Paints a rounded-rectangle multi-stop gradient with optional stroke.
pub fn paint_rounded_gradient(
    painter: &Painter,
    rect: Rect,
    radius: CornerRadius,
    stops: &[(f32, Color32)],
    axis: GradientAxis,
    stroke: Option<Stroke>,
) {
    for shape in rounded_gradient_shapes(rect, radius, stops, axis, stroke) {
        painter.add(shape);
    }
}

/// Builds a soft elevation drop shadow shape when `rect` and `color` are visible.
pub fn soft_shadow_shape(
    rect: Rect,
    radius: CornerRadius,
    color: Color32,
    blur: u8,
    offset: [i8; 2],
) -> Option<Shape> {
    if rect.width() <= 0.0 || rect.height() <= 0.0 || color.a() == 0 {
        return None;
    }
    let shadow = egui::Shadow {
        offset,
        blur,
        spread: 0,
        color,
    };
    Some(Shape::Rect(shadow.as_shape(rect, radius)))
}

/// Paints a soft elevation drop shadow behind a rounded rectangle.
pub fn paint_soft_shadow(
    painter: &Painter,
    rect: Rect,
    radius: CornerRadius,
    color: Color32,
    blur: u8,
    offset: [i8; 2],
) {
    if let Some(shape) = soft_shadow_shape(rect, radius, color, blur, offset) {
        painter.add(shape);
    }
}

/// Computes WCAG 2.1 relative luminance (`0.0` black .. `1.0` white) for an sRGB color.
#[cfg_attr(not(test), allow(dead_code))]
pub fn relative_luminance(c: Color32) -> f32 {
    let lin = |v: u8| -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
}

/// Computes WCAG 2.1 contrast ratio (`1.0 .. 21.0`) between two opaque colors.
#[cfg_attr(not(test), allow(dead_code))]
pub fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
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
            Rect::from_min_max(Pos2::new(x0, rect.top()), Pos2::new(x1, rect.bottom()))
        } else {
            let y0 = rect.top() + rect.height() * t0;
            let y1 = rect.top() + rect.height() * t1;
            Rect::from_min_max(Pos2::new(rect.left(), y0), Pos2::new(rect.right(), y1))
        };
        painter.rect_filled(seg, CornerRadius::ZERO, col);
    }
}

/// Computes the top prism accent strip inset strictly inside a rounded card's flat top span
/// so square hairline segments never poke past the NW/NE corner arcs.
pub fn clipped_prism_strip_rect(card_rect: Rect, corner_radius: u8, thickness: f32) -> Rect {
    let inset = (corner_radius as f32).min(card_rect.width().max(0.0) * 0.25);
    let left = card_rect.left() + inset;
    let right = (card_rect.right() - inset).max(left);
    let top = card_rect.top() + 1.0;
    let bottom = (top + thickness).min(card_rect.bottom());
    Rect::from_min_max(Pos2::new(left, top), Pos2::new(right, bottom))
}

/// Paints a miniature 3-pane LVZ preview card thumbnail for the Style Studio modal.
pub fn paint_theme_preview(painter: &Painter, rect: Rect, preset: ThemePreset, selected: bool) {
    let t = preset.spec();
    let r = t.card_radius.min(10);
    let cr = CornerRadius::same(r);

    paint_soft_shadow(painter, rect, cr, t.shadow_color, 8, [0, 2]);

    if t.has_gradients {
        paint_rounded_gradient(
            painter,
            rect,
            cr,
            &t.chat_bg_stops(),
            GradientAxis::Diagonal,
            None,
        );
    } else {
        painter.rect_filled(rect, cr, t.chat_bg);
    }

    let rail_w = (rect.width() * 0.14).round().max(12.0);
    let side_w = (rect.width() * 0.28).round().max(26.0);

    let rail_r = Rect::from_min_max(rect.min, Pos2::new(rect.left() + rail_w, rect.bottom()));
    let rail_cr = CornerRadius {
        nw: r,
        sw: r,
        ne: 0,
        se: 0,
    };
    if t.has_gradients {
        paint_rounded_gradient(
            painter,
            rail_r,
            rail_cr,
            &t.rail_stops(),
            GradientAxis::Vertical,
            None,
        );
    } else {
        painter.rect_filled(rail_r, rail_cr, t.rail_bg);
    }

    let side_r = Rect::from_min_max(
        Pos2::new(rail_r.right(), rect.top()),
        Pos2::new(rail_r.right() + side_w, rect.bottom()),
    );
    painter.rect_filled(side_r, CornerRadius::ZERO, t.sidebar_bg);
    painter.line_segment(
        [
            Pos2::new(side_r.right(), side_r.top()),
            Pos2::new(side_r.right(), side_r.bottom()),
        ],
        Stroke::new(0.8_f32, t.border),
    );

    let side_row = Rect::from_min_size(
        Pos2::new(side_r.left() + 4.0, side_r.top() + 9.0),
        Vec2::new((side_r.width() - 8.0).max(8.0), 11.0),
    );
    if t.has_gradients {
        paint_rounded_gradient(
            painter,
            side_row,
            CornerRadius::same(4),
            &t.sidebar_sel_stops(),
            GradientAxis::Horizontal,
            None,
        );
    } else {
        painter.rect_filled(side_row, CornerRadius::same(3), t.sidebar_item_selected);
    }
    painter.rect_filled(
        Rect::from_min_size(
            Pos2::new(side_row.left() + 1.5, side_row.top() + 2.0),
            Vec2::new(2.0, side_row.height() - 4.0),
        ),
        CornerRadius::same(1),
        t.sidebar_selected_bar,
    );

    let active_pill = Rect::from_center_size(
        Pos2::new(rail_r.center().x, rail_r.top() + 13.0),
        Vec2::splat(9.0),
    );
    if t.has_gradients {
        paint_rounded_gradient(
            painter,
            active_pill,
            CornerRadius::same(4),
            &t.accent_stops(),
            GradientAxis::Diagonal,
            None,
        );
    } else {
        painter.rect_filled(active_pill, CornerRadius::same(3), t.rail_icon_active_bg);
    }

    let chat_x = side_r.right() + 6.0;
    let bubble_w = (rect.right() - chat_x - 8.0).max(20.0);
    let br = t.bubble_radius.min(6);
    let peer_r = Rect::from_min_size(
        Pos2::new(chat_x, rect.top() + 8.0),
        Vec2::new((bubble_w * 0.62).max(16.0), 11.0),
    );
    painter.rect(
        peer_r,
        CornerRadius::same(br),
        t.peer_bubble_bg,
        Stroke::new(0.8_f32, t.peer_bubble_border),
        StrokeKind::Inside,
    );

    let self_w = (bubble_w * 0.68).max(16.0);
    let self_r = Rect::from_min_size(
        Pos2::new(rect.right() - 8.0 - self_w, rect.top() + 23.0),
        Vec2::new(self_w, 11.0),
    );
    if t.has_gradients {
        paint_rounded_gradient(
            painter,
            self_r,
            CornerRadius::same(br),
            &t.self_bubble_stops(),
            GradientAxis::Diagonal,
            Some(Stroke::new(0.8_f32, t.self_bubble_border)),
        );
    } else {
        painter.rect(
            self_r,
            CornerRadius::same(br),
            t.self_bubble_bg,
            Stroke::new(0.8_f32, t.self_bubble_border),
            StrokeKind::Inside,
        );
    }

    // Miniature floating composer pill
    let comp_r = Rect::from_min_size(
        Pos2::new(chat_x, rect.bottom() - 12.0),
        Vec2::new((bubble_w).max(18.0), 7.5),
    );
    painter.rect(
        comp_r,
        CornerRadius::same(4),
        t.composer_bg,
        Stroke::new(0.6_f32, t.border),
        StrokeKind::Inside,
    );

    if t.has_prism_accents {
        let strip = clipped_prism_strip_rect(rect, r, 2.5);
        paint_prism_hairline(painter, strip);
    }

    let stroke = if selected {
        Stroke::new(2.0_f32, t.accent)
    } else {
        Stroke::new(1.0_f32, t.border)
    };
    painter.rect_stroke(rect, cr, stroke, StrokeKind::Inside);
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
        assert_eq!(ThemePreset::ALL.len(), 9);
        assert!(ThemePreset::PastelAura.spec().has_gradients);
        assert!(!ThemePreset::PastelAura.spec().is_dark);
        assert!(!ThemePreset::PastelMint.spec().is_dark);
        assert!(ThemePreset::PastelDusk.spec().is_dark);
        assert!(ThemePreset::ObsidianPrism.spec().has_prism_accents);
        assert!(!ThemePreset::ZaloClassic.spec().is_dark);
        assert!(!ThemePreset::WarmPaper.spec().is_dark);
        assert!(!ThemePreset::TerminalMatrix.spec().has_gradients);
    }

    #[test]
    fn unknown_theme_id_falls_back_to_pastel_aura_and_persists() {
        assert_eq!(
            ThemePreset::from_id("does_not_exist"),
            ThemePreset::PastelAura
        );
        let tmp = std::env::temp_dir().join(format!("lvz_theme_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(ThemePreset::load_from_dir(&tmp), ThemePreset::PastelAura);
        ThemePreset::ObsidianPrism.save_to_dir(&tmp);
        assert_eq!(ThemePreset::load_from_dir(&tmp), ThemePreset::ObsidianPrism);
        ThemePreset::PastelDusk.save_to_dir(&tmp);
        assert_eq!(ThemePreset::load_from_dir(&tmp), ThemePreset::PastelDusk);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wcag_contrast_passes_across_all_gradient_stops_and_surfaces() {
        for &preset in &[
            ThemePreset::PastelAura,
            ThemePreset::PastelMint,
            ThemePreset::PastelDusk,
            ThemePreset::ObsidianPrism,
            ThemePreset::ZaloClassic,
            ThemePreset::WarmPaper,
            ThemePreset::NordicSlate,
            ThemePreset::TerminalMatrix,
            ThemePreset::TokyoNight,
        ] {
            let s = preset.spec();
            let name = preset.display_name();

            // Primary text on chat gradient stops, sidebar, card, input, header, composer, selected sidebar
            for stop in s.chat_bg_grad {
                assert!(
                    contrast_ratio(s.text_primary, stop) >= 4.5,
                    "{name}: text_primary vs chat_bg_grad stop"
                );
                assert!(
                    contrast_ratio(s.text_muted, stop) >= 3.5,
                    "{name}: text_muted vs chat_bg_grad stop"
                );
            }
            for bg in [
                s.sidebar_bg,
                s.card_bg,
                s.input_bg,
                s.header_bg,
                s.composer_bg,
                s.sidebar_sel_grad[0],
                s.sidebar_sel_grad[1],
            ] {
                assert!(
                    contrast_ratio(s.text_primary, bg) >= 4.5,
                    "{name}: text_primary vs surface {bg:?}"
                );
                assert!(
                    contrast_ratio(s.text_muted, bg) >= 3.5,
                    "{name}: text_muted vs surface {bg:?}"
                );
            }

            // Self & peer bubbles
            for stop in s.self_bubble_grad {
                assert!(
                    contrast_ratio(s.self_bubble_text, stop) >= 4.5,
                    "{name}: self_bubble_text vs self_bubble_grad stop {stop:?}"
                );
                assert!(
                    contrast_ratio(s.self_bubble_meta, stop) >= 3.5,
                    "{name}: self_bubble_meta vs self_bubble_grad stop {stop:?}"
                );
                if matches!(
                    preset,
                    ThemePreset::PastelAura
                        | ThemePreset::PastelMint
                        | ThemePreset::PastelDusk
                        | ThemePreset::NordicSlate
                ) {
                    assert!(
                        contrast_ratio(s.accent, stop) >= 4.5,
                        "{name}: accent link vs self_bubble_grad stop {stop:?}"
                    );
                }
            }
            assert!(
                contrast_ratio(s.peer_bubble_text, s.peer_bubble_bg) >= 4.5,
                "{name}: peer_bubble_text vs peer_bubble_bg"
            );
            assert!(
                contrast_ratio(s.peer_bubble_meta, s.peer_bubble_bg) >= 3.5,
                "{name}: peer_bubble_meta vs peer_bubble_bg"
            );

            // Buttons, badges, rail icons
            for stop in s.accent_grad {
                assert!(
                    contrast_ratio(s.accent_fg, stop) >= 4.5,
                    "{name}: accent_fg vs accent_grad stop {stop:?}"
                );
            }
            assert!(
                contrast_ratio(s.badge_fg, s.badge_bg) >= 4.0,
                "{name}: badge_fg vs badge_bg"
            );
            for stop in s.rail_grad {
                assert!(
                    contrast_ratio(s.rail_icon_fg, stop) >= 4.5,
                    "{name}: rail_icon_fg vs rail_grad stop {stop:?}"
                );
            }
            assert!(
                contrast_ratio(s.rail_icon_active_fg, s.rail_icon_active_bg) >= 4.5,
                "{name}: rail_icon_active_fg vs rail_icon_active_bg"
            );
        }

        // Strict pastel check: >= 4.5:1 on links, muted meta on cards, badges & online dot
        for &preset in &[
            ThemePreset::PastelAura,
            ThemePreset::PastelMint,
            ThemePreset::PastelDusk,
        ] {
            let s = preset.spec();
            let name = preset.display_name();
            assert!(contrast_ratio(s.accent, s.card_bg) >= 4.5, "{name} accent on card_bg");
            assert!(contrast_ratio(s.accent, s.peer_bubble_bg) >= 4.5, "{name} accent on peer_bubble_bg");
            assert!(contrast_ratio(s.badge_fg, s.badge_bg) >= 4.5, "{name} badge contrast");
            assert!(contrast_ratio(s.online_dot, s.header_bg) >= 4.5, "{name} online_dot on header_bg");
            assert!(contrast_ratio(s.text_muted, s.card_bg) >= 4.5, "{name} text_muted on card_bg");
        }
    }

    #[test]
    fn gradient_helpers_sample_smoothly_and_guard_empty_rects() {
        let stops = [
            (0.0, Color32::from_rgb(100, 150, 200)),
            (0.5, Color32::from_rgb(150, 150, 220)),
            (1.0, Color32::from_rgb(200, 150, 240)),
        ];
        assert_eq!(sample_gradient(&[], 0.5), Color32::TRANSPARENT);
        assert_eq!(sample_gradient(&stops, -1.0), stops[0].1);
        assert_eq!(sample_gradient(&stops, 0.5), stops[1].1);
        assert_eq!(sample_gradient(&stops, 2.0), stops[2].1);

        let zero_rect = Rect::from_min_size(Pos2::ZERO, Vec2::ZERO);
        assert!(linear_gradient_mesh(zero_rect, &stops, GradientAxis::Diagonal).is_none());
        assert!(rounded_gradient_mesh(zero_rect, CornerRadius::same(12), &stops, GradientAxis::Horizontal).is_none());
        assert!(soft_shadow_shape(zero_rect, CornerRadius::same(12), Color32::BLACK, 10, [0, 2]).is_none());

        let normal_rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(160.0, 56.0));
        let mesh = rounded_gradient_mesh(
            normal_rect,
            CornerRadius {
                nw: 14,
                ne: 14,
                sw: 5,
                se: 14,
            },
            &stops,
            GradientAxis::Diagonal,
        )
        .expect("rounded gradient mesh");
        assert!(!mesh.vertices.is_empty());
        assert!(!mesh.indices.is_empty());
        assert_eq!(mesh.indices.len() % 3, 0);
        for v in &mesh.vertices {
            assert!(v.pos.x >= normal_rect.left() - 0.1 && v.pos.x <= normal_rect.right() + 0.1);
            assert!(v.pos.y >= normal_rect.top() - 0.1 && v.pos.y <= normal_rect.bottom() + 0.1);
        }

        // Tiny pill fallback
        let tiny_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(18.0, 16.0));
        let tiny_mesh = rounded_gradient_mesh(
            tiny_rect,
            CornerRadius::same(12),
            &stops[..2],
            GradientAxis::Horizontal,
        )
        .expect("tiny rounded gradient mesh");
        assert!(!tiny_mesh.indices.is_empty());
    }

    #[test]
    fn nordic_slate_link_and_accent_meet_wcag_aa_contrast() {
        let s = ThemePreset::NordicSlate.spec();
        for stop in s.self_bubble_grad {
            let ratio = contrast_ratio(s.accent, stop);
            assert!(
                ratio >= 4.5,
                "NordicSlate accent vs self_bubble_grad {stop:?} contrast {ratio:.2} < 4.5"
            );
        }
        assert!(contrast_ratio(s.accent, s.self_bubble_bg) >= 4.5);
        assert!(contrast_ratio(s.accent, s.peer_bubble_bg) >= 4.5);
        assert!(contrast_ratio(s.accent, s.card_bg) >= 4.5);
        for stop in s.chat_bg_grad {
            assert!(contrast_ratio(s.accent, stop) >= 4.5);
        }
        for stop in s.sidebar_sel_grad {
            assert!(contrast_ratio(s.accent, stop) >= 4.5);
        }
        for stop in s.accent_grad {
            assert!(contrast_ratio(s.accent_fg, stop) >= 4.5);
        }
        assert!(contrast_ratio(s.badge_fg, s.badge_bg) >= 4.5);
        assert!(
            contrast_ratio(s.error_fg, s.card_bg) >= 4.5,
            "NordicSlate error_fg vs card_bg contrast {:.2} < 4.5",
            contrast_ratio(s.error_fg, s.card_bg)
        );
        assert!(
            contrast_ratio(s.error_fg, s.header_bg) >= 4.5,
            "NordicSlate error_fg vs header_bg contrast {:.2} < 4.5",
            contrast_ratio(s.error_fg, s.header_bg)
        );
    }

    #[test]
    fn obsidian_prism_preview_hairline_stays_inside_rounded_corners() {
        let spec = ThemePreset::ObsidianPrism.spec();
        let r = spec.card_radius.min(10);
        let card = Rect::from_min_size(Pos2::new(20.0, 30.0), Vec2::new(220.0, 54.0));
        let strip = clipped_prism_strip_rect(card, r, 2.5);
        assert!(strip.left() >= card.left() + r as f32);
        assert!(strip.right() <= card.right() - r as f32);
        assert!(strip.top() > card.top());
        assert!(strip.bottom() <= card.bottom());
        assert!(strip.width() > 100.0);
    }
}
