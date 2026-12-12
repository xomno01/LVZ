//! Multi-style GPU UI theme engine for LVZ (24 Curated Themes + Per-Theme Customization Store).

use crate::storage::Storage;
use egui::{Color32, CornerRadius, Mesh, Painter, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

const THEME_FILE_NAME: &str = "ui_theme.txt";
const THEME_STORE_FILE_NAME: &str = "theme_store.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeCategory {
    Pastel,
    Light,
    Dark,
    Neon,
    Nature,
}

impl ThemeCategory {
    pub const ALL: [ThemeCategory; 5] = [
        ThemeCategory::Pastel,
        ThemeCategory::Light,
        ThemeCategory::Dark,
        ThemeCategory::Neon,
        ThemeCategory::Nature,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            ThemeCategory::Pastel => "Pastel",
            ThemeCategory::Light => "Sáng",
            ThemeCategory::Dark => "Tối",
            ThemeCategory::Neon => "Neon",
            ThemeCategory::Nature => "Thiên nhiên",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemePreset {
    PastelAura,
    PastelMint,
    PastelDusk,
    SakuraBlush,
    PeachSorbet,
    MatchaLatte,
    ObsidianPrism,
    ZaloClassic,
    WarmPaper,
    NordicSlate,
    CoastalSand,
    SolarizedCream,
    MidnightForest,
    EspressoNoir,
    CatppuccinMocha,
    RosePine,
    DraculaVelvet,
    TerminalMatrix,
    TokyoNight,
    SynthwaveSunset,
    CyberAmber,
    OceanAbyss,
    AuroraBorealis,
    CrimsonVelvet,
}

impl ThemePreset {
    pub const ALL: [ThemePreset; 24] = [
        ThemePreset::PastelAura,
        ThemePreset::PastelMint,
        ThemePreset::PastelDusk,
        ThemePreset::SakuraBlush,
        ThemePreset::PeachSorbet,
        ThemePreset::MatchaLatte,
        ThemePreset::ObsidianPrism,
        ThemePreset::ZaloClassic,
        ThemePreset::WarmPaper,
        ThemePreset::NordicSlate,
        ThemePreset::CoastalSand,
        ThemePreset::SolarizedCream,
        ThemePreset::MidnightForest,
        ThemePreset::EspressoNoir,
        ThemePreset::CatppuccinMocha,
        ThemePreset::RosePine,
        ThemePreset::DraculaVelvet,
        ThemePreset::TerminalMatrix,
        ThemePreset::TokyoNight,
        ThemePreset::SynthwaveSunset,
        ThemePreset::CyberAmber,
        ThemePreset::OceanAbyss,
        ThemePreset::AuroraBorealis,
        ThemePreset::CrimsonVelvet,
    ];

    pub const fn category(self) -> ThemeCategory {
        match self {
            ThemePreset::PastelAura
            | ThemePreset::PastelMint
            | ThemePreset::PastelDusk
            | ThemePreset::SakuraBlush
            | ThemePreset::PeachSorbet
            | ThemePreset::MatchaLatte => ThemeCategory::Pastel,
            ThemePreset::ZaloClassic
            | ThemePreset::WarmPaper
            | ThemePreset::CoastalSand
            | ThemePreset::SolarizedCream => ThemeCategory::Light,
            ThemePreset::ObsidianPrism
            | ThemePreset::NordicSlate
            | ThemePreset::MidnightForest
            | ThemePreset::EspressoNoir
            | ThemePreset::CatppuccinMocha
            | ThemePreset::RosePine
            | ThemePreset::DraculaVelvet => ThemeCategory::Dark,
            ThemePreset::TerminalMatrix
            | ThemePreset::TokyoNight
            | ThemePreset::SynthwaveSunset
            | ThemePreset::CyberAmber => ThemeCategory::Neon,
            ThemePreset::OceanAbyss
            | ThemePreset::AuroraBorealis
            | ThemePreset::CrimsonVelvet => ThemeCategory::Nature,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => "pastel_aura",
            ThemePreset::PastelMint => "pastel_mint",
            ThemePreset::PastelDusk => "pastel_dusk",
            ThemePreset::SakuraBlush => "sakura_blush",
            ThemePreset::PeachSorbet => "peach_sorbet",
            ThemePreset::MatchaLatte => "matcha_latte",
            ThemePreset::ObsidianPrism => "obsidian_prism",
            ThemePreset::ZaloClassic => "zalo_classic",
            ThemePreset::WarmPaper => "warm_paper",
            ThemePreset::NordicSlate => "nordic_slate",
            ThemePreset::CoastalSand => "coastal_sand",
            ThemePreset::SolarizedCream => "solarized_cream",
            ThemePreset::MidnightForest => "midnight_forest",
            ThemePreset::EspressoNoir => "espresso_noir",
            ThemePreset::CatppuccinMocha => "catppuccin_mocha",
            ThemePreset::RosePine => "rose_pine",
            ThemePreset::DraculaVelvet => "dracula_velvet",
            ThemePreset::TerminalMatrix => "terminal_matrix",
            ThemePreset::TokyoNight => "tokyo_night",
            ThemePreset::SynthwaveSunset => "synthwave_sunset",
            ThemePreset::CyberAmber => "cyber_amber",
            ThemePreset::OceanAbyss => "ocean_abyss",
            ThemePreset::AuroraBorealis => "aurora_borealis",
            ThemePreset::CrimsonVelvet => "crimson_velvet",
        }
    }

    pub fn from_id(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pastel_aura" => ThemePreset::PastelAura,
            "pastel_mint" => ThemePreset::PastelMint,
            "pastel_dusk" => ThemePreset::PastelDusk,
            "sakura_blush" => ThemePreset::SakuraBlush,
            "peach_sorbet" => ThemePreset::PeachSorbet,
            "matcha_latte" => ThemePreset::MatchaLatte,
            "obsidian_prism" => ThemePreset::ObsidianPrism,
            "zalo_classic" => ThemePreset::ZaloClassic,
            "nordic_slate" => ThemePreset::NordicSlate,
            "warm_paper" => ThemePreset::WarmPaper,
            "coastal_sand" => ThemePreset::CoastalSand,
            "solarized_cream" => ThemePreset::SolarizedCream,
            "midnight_forest" => ThemePreset::MidnightForest,
            "espresso_noir" => ThemePreset::EspressoNoir,
            "catppuccin_mocha" => ThemePreset::CatppuccinMocha,
            "rose_pine" => ThemePreset::RosePine,
            "dracula_velvet" => ThemePreset::DraculaVelvet,
            "terminal_matrix" => ThemePreset::TerminalMatrix,
            "tokyo_night" => ThemePreset::TokyoNight,
            "synthwave_sunset" => ThemePreset::SynthwaveSunset,
            "cyber_amber" => ThemePreset::CyberAmber,
            "ocean_abyss" => ThemePreset::OceanAbyss,
            "aurora_borealis" => ThemePreset::AuroraBorealis,
            "crimson_velvet" => ThemePreset::CrimsonVelvet,
            _ => ThemePreset::PastelAura,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => "Pastel Aura",
            ThemePreset::PastelMint => "Pastel Mint Breeze",
            ThemePreset::PastelDusk => "Pastel Lavender Dusk",
            ThemePreset::SakuraBlush => "Sakura Blush",
            ThemePreset::PeachSorbet => "Peach Sorbet",
            ThemePreset::MatchaLatte => "Matcha Latte",
            ThemePreset::ObsidianPrism => "Obsidian Prism",
            ThemePreset::ZaloClassic => "Zalo Classic",
            ThemePreset::WarmPaper => "Warm Paper",
            ThemePreset::NordicSlate => "Nordic Slate",
            ThemePreset::CoastalSand => "Coastal Sand",
            ThemePreset::SolarizedCream => "Solarized Cream",
            ThemePreset::MidnightForest => "Midnight Forest",
            ThemePreset::EspressoNoir => "Espresso Noir",
            ThemePreset::CatppuccinMocha => "Catppuccin Mocha",
            ThemePreset::RosePine => "Rosé Pine",
            ThemePreset::DraculaVelvet => "Dracula Velvet",
            ThemePreset::TerminalMatrix => "Terminal Matrix",
            ThemePreset::TokyoNight => "Tokyo Night",
            ThemePreset::SynthwaveSunset => "Synthwave Sunset",
            ThemePreset::CyberAmber => "Cyber Amber",
            ThemePreset::OceanAbyss => "Ocean Abyss",
            ThemePreset::AuroraBorealis => "Aurora Borealis",
            ThemePreset::CrimsonVelvet => "Crimson Velvet",
        }
    }

    pub const fn tagline(self) -> &'static str {
        match self {
            ThemePreset::PastelAura => {
                "Gradient pastel oải hương - hoa hồng - mây trời dịu sáng (Mặc định)"
            }
            ThemePreset::PastelMint => "Bạc hà ngọc bích & mây xanh dịu mát thanh thoát",
            ThemePreset::PastelDusk => "Hoàng hôn tím oải hương tối êm dịu & ánh trăng sáng rõ",
            ThemePreset::SakuraBlush => "Cánh hoa anh đào hồng phấn dịu ngọt & mây sáng",
            ThemePreset::PeachSorbet => "Kem đào cam phấn ấm áp tươi tắn tràn năng lượng",
            ThemePreset::MatchaLatte => "Trà xanh matcha kem sữa dịu mắt & bình yên",
            ThemePreset::ObsidianPrism => "Antigravity tối sâu + viền quang phổ sắc nét",
            ThemePreset::ZaloClassic => "Sáng hiện đại với thanh xanh dương quen thuộc",
            ThemePreset::WarmPaper => "Giấy ấm biên tập đọc lâu không mỏi mắt",
            ThemePreset::NordicSlate => "Xám Bắc Âu dịu mắt, bong bóng bo tròn lớn",
            ThemePreset::CoastalSand => "Cát trắng biển xanh thanh lịch tối giản ban ngày",
            ThemePreset::SolarizedCream => "Giấy kem Solarized chuẩn lập trình viên kinh điển",
            ThemePreset::MidnightForest => "Rừng thông đêm sâu thẳm & ngọc lục bảo dịu mắt",
            ThemePreset::EspressoNoir => "Cà phê rang đậm trầm ấm với ánh hổ phách tinh tế",
            ThemePreset::CatppuccinMocha => "Bảng màu Mocha tím than hài hòa mượt mà nổi tiếng",
            ThemePreset::RosePine => "Hoa hồng gỗ trầm lắng cùng sắc tím sương đêm",
            ThemePreset::DraculaVelvet => "Nhung tím Dracula tương phản sắc sảo cổ điển",
            ThemePreset::TerminalMatrix => "Đen carbon phosphor xanh lá, góc vuông kỹ thuật",
            ThemePreset::TokyoNight => "Neon đêm chàm tím tương phản cao",
            ThemePreset::SynthwaveSunset => "Hoàng hôn synthwave hồng tím rực rỡ kiểu retro 80s",
            ThemePreset::CyberAmber => "Đen công nghiệp + hổ phách phát sáng + viền Prism",
            ThemePreset::OceanAbyss => "Đại dương thẳm xanh lam sâu với ánh san hô phát sáng",
            ThemePreset::AuroraBorealis => "Cực quang phương Bắc chuyển sắc ngọc - tím huyền ảo",
            ThemePreset::CrimsonVelvet => "Nhung đỏ rượu vang sang trọng quyến rũ ban đêm",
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
            ThemePreset::SakuraBlush => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(250, 231, 240),
                rail_grad: [
                    Color32::from_rgb(252, 224, 236),
                    Color32::from_rgb(249, 233, 246),
                    Color32::from_rgb(244, 234, 252),
                ],
                rail_icon_fg: Color32::from_rgb(78, 30, 52),
                rail_icon_hover_bg: Color32::from_rgb(244, 208, 225),
                rail_icon_active_bg: Color32::from_rgb(175, 24, 92),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(253, 246, 249),
                sidebar_item_hover: Color32::from_rgb(248, 232, 240),
                sidebar_item_selected: Color32::from_rgb(244, 218, 232),
                sidebar_selected_bar: Color32::from_rgb(175, 24, 92),
                sidebar_sel_grad: [
                    Color32::from_rgb(249, 222, 236),
                    Color32::from_rgb(242, 224, 248),
                ],
                chat_bg: Color32::from_rgb(253, 241, 246),
                chat_bg_grad: [
                    Color32::from_rgb(253, 236, 244),
                    Color32::from_rgb(251, 240, 250),
                    Color32::from_rgb(246, 240, 252),
                ],
                header_bg: Color32::from_rgb(254, 248, 251),
                composer_bg: Color32::from_rgb(255, 250, 252),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(248, 235, 242),
                border: Color32::from_rgb(235, 206, 220),
                surface_glass: Color32::from_rgba_unmultiplied(255, 248, 251, 240),
                shadow_color: Color32::from_rgba_unmultiplied(136, 36, 82, 20),
                text_primary: Color32::from_rgb(54, 24, 38),
                text_muted: Color32::from_rgb(104, 60, 82),
                accent: Color32::from_rgb(175, 24, 92),
                accent_grad: [
                    Color32::from_rgb(184, 26, 98),
                    Color32::from_rgb(154, 42, 138),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(248, 221, 235),
                self_bubble_grad: [
                    Color32::from_rgb(250, 222, 236),
                    Color32::from_rgb(245, 219, 242),
                    Color32::from_rgb(236, 224, 250),
                ],
                self_bubble_border: Color32::from_rgb(228, 180, 208),
                self_bubble_text: Color32::from_rgb(54, 24, 38),
                self_bubble_meta: Color32::from_rgb(98, 52, 76),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(236, 208, 222),
                peer_bubble_text: Color32::from_rgb(54, 24, 38),
                peer_bubble_meta: Color32::from_rgb(104, 60, 82),
                quote_bg: Color32::from_rgb(249, 232, 241),
                quote_bar: Color32::from_rgb(175, 24, 92),
                badge_bg: Color32::from_rgb(175, 24, 92),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(13, 124, 95),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(190, 18, 60),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 16,
            },
            ThemePreset::PeachSorbet => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(253, 233, 218),
                rail_grad: [
                    Color32::from_rgb(254, 228, 210),
                    Color32::from_rgb(253, 234, 224),
                    Color32::from_rgb(254, 238, 214),
                ],
                rail_icon_fg: Color32::from_rgb(76, 36, 18),
                rail_icon_hover_bg: Color32::from_rgb(248, 212, 190),
                rail_icon_active_bg: Color32::from_rgb(176, 54, 14),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(254, 248, 243),
                sidebar_item_hover: Color32::from_rgb(250, 235, 223),
                sidebar_item_selected: Color32::from_rgb(247, 224, 206),
                sidebar_selected_bar: Color32::from_rgb(176, 54, 14),
                sidebar_sel_grad: [
                    Color32::from_rgb(252, 228, 210),
                    Color32::from_rgb(252, 224, 222),
                ],
                chat_bg: Color32::from_rgb(254, 243, 233),
                chat_bg_grad: [
                    Color32::from_rgb(254, 240, 226),
                    Color32::from_rgb(254, 242, 238),
                    Color32::from_rgb(255, 246, 228),
                ],
                header_bg: Color32::from_rgb(255, 250, 246),
                composer_bg: Color32::from_rgb(255, 252, 249),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(250, 238, 228),
                border: Color32::from_rgb(236, 210, 192),
                surface_glass: Color32::from_rgba_unmultiplied(255, 250, 246, 240),
                shadow_color: Color32::from_rgba_unmultiplied(136, 62, 24, 20),
                text_primary: Color32::from_rgb(56, 30, 18),
                text_muted: Color32::from_rgb(106, 66, 46),
                accent: Color32::from_rgb(176, 54, 14),
                accent_grad: [
                    Color32::from_rgb(184, 58, 16),
                    Color32::from_rgb(172, 42, 68),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(252, 224, 202),
                self_bubble_grad: [
                    Color32::from_rgb(253, 226, 204),
                    Color32::from_rgb(252, 220, 214),
                    Color32::from_rgb(252, 234, 204),
                ],
                self_bubble_border: Color32::from_rgb(232, 186, 156),
                self_bubble_text: Color32::from_rgb(56, 30, 18),
                self_bubble_meta: Color32::from_rgb(104, 62, 40),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(236, 212, 195),
                peer_bubble_text: Color32::from_rgb(56, 30, 18),
                peer_bubble_meta: Color32::from_rgb(106, 66, 46),
                quote_bg: Color32::from_rgb(251, 236, 224),
                quote_bar: Color32::from_rgb(176, 54, 14),
                badge_bg: Color32::from_rgb(184, 38, 62),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(13, 124, 95),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(186, 22, 54),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 16,
            },
            ThemePreset::MatchaLatte => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(225, 238, 214),
                rail_grad: [
                    Color32::from_rgb(219, 236, 206),
                    Color32::from_rgb(228, 240, 218),
                    Color32::from_rgb(222, 240, 228),
                ],
                rail_icon_fg: Color32::from_rgb(30, 54, 28),
                rail_icon_hover_bg: Color32::from_rgb(206, 226, 192),
                rail_icon_active_bg: Color32::from_rgb(54, 92, 16),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(246, 250, 241),
                sidebar_item_hover: Color32::from_rgb(232, 241, 223),
                sidebar_item_selected: Color32::from_rgb(220, 235, 208),
                sidebar_selected_bar: Color32::from_rgb(54, 92, 16),
                sidebar_sel_grad: [
                    Color32::from_rgb(220, 237, 206),
                    Color32::from_rgb(224, 240, 226),
                ],
                chat_bg: Color32::from_rgb(241, 247, 235),
                chat_bg_grad: [
                    Color32::from_rgb(236, 245, 228),
                    Color32::from_rgb(243, 247, 236),
                    Color32::from_rgb(234, 246, 238),
                ],
                header_bg: Color32::from_rgb(249, 252, 245),
                composer_bg: Color32::from_rgb(252, 254, 249),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(235, 242, 228),
                border: Color32::from_rgb(208, 222, 196),
                surface_glass: Color32::from_rgba_unmultiplied(249, 252, 245, 240),
                shadow_color: Color32::from_rgba_unmultiplied(46, 78, 28, 20),
                text_primary: Color32::from_rgb(26, 46, 24),
                text_muted: Color32::from_rgb(66, 90, 62),
                accent: Color32::from_rgb(54, 92, 16),
                accent_grad: [
                    Color32::from_rgb(54, 92, 16),
                    Color32::from_rgb(28, 102, 74),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(218, 236, 202),
                self_bubble_grad: [
                    Color32::from_rgb(216, 236, 200),
                    Color32::from_rgb(224, 240, 212),
                    Color32::from_rgb(210, 236, 222),
                ],
                self_bubble_border: Color32::from_rgb(176, 208, 156),
                self_bubble_text: Color32::from_rgb(26, 46, 24),
                self_bubble_meta: Color32::from_rgb(60, 88, 56),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(210, 224, 198),
                peer_bubble_text: Color32::from_rgb(26, 46, 24),
                peer_bubble_meta: Color32::from_rgb(66, 90, 62),
                quote_bg: Color32::from_rgb(232, 242, 222),
                quote_bar: Color32::from_rgb(54, 92, 16),
                badge_bg: Color32::from_rgb(180, 48, 72),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(20, 114, 72),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(186, 22, 54),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 10,
                bubble_radius: 14,
            },
            ThemePreset::CoastalSand => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(232, 228, 218),
                rail_grad: [
                    Color32::from_rgb(230, 225, 214),
                    Color32::from_rgb(228, 232, 228),
                    Color32::from_rgb(220, 232, 236),
                ],
                rail_icon_fg: Color32::from_rgb(26, 42, 58),
                rail_icon_hover_bg: Color32::from_rgb(212, 216, 212),
                rail_icon_active_bg: Color32::from_rgb(12, 102, 128),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(250, 247, 242),
                sidebar_item_hover: Color32::from_rgb(238, 236, 230),
                sidebar_item_selected: Color32::from_rgb(222, 235, 240),
                sidebar_selected_bar: Color32::from_rgb(12, 102, 128),
                sidebar_sel_grad: [
                    Color32::from_rgb(219, 236, 242),
                    Color32::from_rgb(232, 235, 226),
                ],
                chat_bg: Color32::from_rgb(246, 242, 234),
                chat_bg_grad: [
                    Color32::from_rgb(246, 241, 232),
                    Color32::from_rgb(243, 243, 238),
                    Color32::from_rgb(236, 243, 246),
                ],
                header_bg: Color32::from_rgb(252, 250, 246),
                composer_bg: Color32::from_rgb(254, 253, 250),
                card_bg: Color32::WHITE,
                input_bg: Color32::from_rgb(239, 236, 228),
                border: Color32::from_rgb(214, 210, 200),
                surface_glass: Color32::from_rgba_unmultiplied(252, 250, 246, 242),
                shadow_color: Color32::from_rgba_unmultiplied(36, 54, 72, 18),
                text_primary: Color32::from_rgb(24, 36, 52),
                text_muted: Color32::from_rgb(72, 86, 104),
                accent: Color32::from_rgb(12, 102, 128),
                accent_grad: [
                    Color32::from_rgb(12, 102, 128),
                    Color32::from_rgb(22, 92, 146),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(214, 235, 242),
                self_bubble_grad: [
                    Color32::from_rgb(212, 234, 242),
                    Color32::from_rgb(220, 237, 242),
                    Color32::from_rgb(230, 236, 226),
                ],
                self_bubble_border: Color32::from_rgb(174, 206, 218),
                self_bubble_text: Color32::from_rgb(22, 36, 50),
                self_bubble_meta: Color32::from_rgb(60, 82, 98),
                peer_bubble_bg: Color32::WHITE,
                peer_bubble_border: Color32::from_rgb(216, 212, 202),
                peer_bubble_text: Color32::from_rgb(24, 36, 52),
                peer_bubble_meta: Color32::from_rgb(72, 86, 104),
                quote_bg: Color32::from_rgb(234, 238, 238),
                quote_bar: Color32::from_rgb(12, 102, 128),
                badge_bg: Color32::from_rgb(190, 42, 74),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(13, 124, 95),
                warn_fg: Color32::from_rgb(166, 76, 8),
                error_fg: Color32::from_rgb(186, 22, 54),
                window_radius: 12,
                card_radius: 10,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::SolarizedCream => ThemeSpec {
                is_dark: false,
                has_prism_accents: false,
                has_gradients: false,
                rail_bg: Color32::from_rgb(238, 232, 213),
                rail_grad: [
                    Color32::from_rgb(238, 232, 213),
                    Color32::from_rgb(238, 232, 213),
                    Color32::from_rgb(238, 232, 213),
                ],
                rail_icon_fg: Color32::from_rgb(24, 52, 62),
                rail_icon_hover_bg: Color32::from_rgb(224, 217, 196),
                rail_icon_active_bg: Color32::from_rgb(32, 92, 148),
                rail_icon_active_fg: Color32::WHITE,
                sidebar_bg: Color32::from_rgb(246, 240, 221),
                sidebar_item_hover: Color32::from_rgb(238, 232, 213),
                sidebar_item_selected: Color32::from_rgb(225, 228, 216),
                sidebar_selected_bar: Color32::from_rgb(32, 92, 148),
                sidebar_sel_grad: [
                    Color32::from_rgb(225, 228, 216),
                    Color32::from_rgb(225, 228, 216),
                ],
                chat_bg: Color32::from_rgb(253, 246, 227),
                chat_bg_grad: [
                    Color32::from_rgb(253, 246, 227),
                    Color32::from_rgb(253, 246, 227),
                    Color32::from_rgb(253, 246, 227),
                ],
                header_bg: Color32::from_rgb(247, 241, 223),
                composer_bg: Color32::from_rgb(255, 250, 236),
                card_bg: Color32::from_rgb(255, 251, 240),
                input_bg: Color32::from_rgb(240, 234, 216),
                border: Color32::from_rgb(214, 206, 184),
                surface_glass: Color32::from_rgba_unmultiplied(253, 246, 227, 245),
                shadow_color: Color32::from_rgba_unmultiplied(48, 42, 24, 18),
                text_primary: Color32::from_rgb(18, 48, 56),
                text_muted: Color32::from_rgb(62, 88, 96),
                accent: Color32::from_rgb(32, 92, 148),
                accent_grad: [
                    Color32::from_rgb(32, 92, 148),
                    Color32::from_rgb(32, 92, 148),
                ],
                accent_fg: Color32::WHITE,
                self_bubble_bg: Color32::from_rgb(226, 234, 228),
                self_bubble_grad: [
                    Color32::from_rgb(226, 234, 228),
                    Color32::from_rgb(226, 234, 228),
                    Color32::from_rgb(226, 234, 228),
                ],
                self_bubble_border: Color32::from_rgb(182, 200, 198),
                self_bubble_text: Color32::from_rgb(18, 48, 56),
                self_bubble_meta: Color32::from_rgb(56, 84, 92),
                peer_bubble_bg: Color32::from_rgb(255, 251, 240),
                peer_bubble_border: Color32::from_rgb(218, 210, 188),
                peer_bubble_text: Color32::from_rgb(18, 48, 56),
                peer_bubble_meta: Color32::from_rgb(62, 88, 96),
                quote_bg: Color32::from_rgb(238, 232, 213),
                quote_bar: Color32::from_rgb(42, 118, 112),
                badge_bg: Color32::from_rgb(196, 48, 44),
                badge_fg: Color32::WHITE,
                online_dot: Color32::from_rgb(48, 122, 16),
                warn_fg: Color32::from_rgb(164, 86, 4),
                error_fg: Color32::from_rgb(196, 44, 44),
                window_radius: 10,
                card_radius: 8,
                widget_radius: 6,
                bubble_radius: 10,
            },
            ThemePreset::MidnightForest => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(12, 28, 22),
                rail_grad: [
                    Color32::from_rgb(10, 24, 19),
                    Color32::from_rgb(13, 30, 24),
                    Color32::from_rgb(16, 36, 30),
                ],
                rail_icon_fg: Color32::from_rgb(192, 226, 208),
                rail_icon_hover_bg: Color32::from_rgb(22, 48, 38),
                rail_icon_active_bg: Color32::from_rgb(52, 211, 153),
                rail_icon_active_fg: Color32::from_rgb(10, 24, 18),
                sidebar_bg: Color32::from_rgb(14, 30, 24),
                sidebar_item_hover: Color32::from_rgb(21, 44, 36),
                sidebar_item_selected: Color32::from_rgb(24, 56, 44),
                sidebar_selected_bar: Color32::from_rgb(52, 211, 153),
                sidebar_sel_grad: [
                    Color32::from_rgb(22, 54, 42),
                    Color32::from_rgb(24, 62, 52),
                ],
                chat_bg: Color32::from_rgb(11, 24, 20),
                chat_bg_grad: [
                    Color32::from_rgb(10, 22, 18),
                    Color32::from_rgb(13, 28, 23),
                    Color32::from_rgb(15, 32, 28),
                ],
                header_bg: Color32::from_rgb(15, 33, 26),
                composer_bg: Color32::from_rgb(16, 35, 28),
                card_bg: Color32::from_rgb(21, 43, 35),
                input_bg: Color32::from_rgb(12, 27, 22),
                border: Color32::from_rgb(38, 72, 58),
                surface_glass: Color32::from_rgba_unmultiplied(15, 33, 26, 238),
                shadow_color: Color32::from_rgba_unmultiplied(4, 10, 8, 92),
                text_primary: Color32::from_rgb(232, 246, 238),
                text_muted: Color32::from_rgb(150, 186, 168),
                accent: Color32::from_rgb(52, 211, 153),
                accent_grad: [
                    Color32::from_rgb(52, 211, 153),
                    Color32::from_rgb(45, 212, 191),
                ],
                accent_fg: Color32::from_rgb(10, 24, 18),
                self_bubble_bg: Color32::from_rgb(18, 56, 44),
                self_bubble_grad: [
                    Color32::from_rgb(18, 54, 42),
                    Color32::from_rgb(22, 64, 52),
                    Color32::from_rgb(24, 60, 62),
                ],
                self_bubble_border: Color32::from_rgb(46, 118, 92),
                self_bubble_text: Color32::from_rgb(236, 250, 242),
                self_bubble_meta: Color32::from_rgb(164, 212, 190),
                peer_bubble_bg: Color32::from_rgb(21, 43, 35),
                peer_bubble_border: Color32::from_rgb(42, 78, 64),
                peer_bubble_text: Color32::from_rgb(232, 246, 238),
                peer_bubble_meta: Color32::from_rgb(150, 186, 168),
                quote_bg: Color32::from_rgb(26, 54, 44),
                quote_bar: Color32::from_rgb(52, 211, 153),
                badge_bg: Color32::from_rgb(251, 146, 60),
                badge_fg: Color32::from_rgb(20, 14, 8),
                online_dot: Color32::from_rgb(74, 222, 128),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 12,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::EspressoNoir => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(26, 20, 18),
                rail_grad: [
                    Color32::from_rgb(24, 18, 16),
                    Color32::from_rgb(28, 21, 18),
                    Color32::from_rgb(32, 24, 20),
                ],
                rail_icon_fg: Color32::from_rgb(228, 212, 198),
                rail_icon_hover_bg: Color32::from_rgb(46, 36, 30),
                rail_icon_active_bg: Color32::from_rgb(245, 168, 66),
                rail_icon_active_fg: Color32::from_rgb(24, 16, 10),
                sidebar_bg: Color32::from_rgb(28, 22, 20),
                sidebar_item_hover: Color32::from_rgb(40, 31, 28),
                sidebar_item_selected: Color32::from_rgb(56, 40, 32),
                sidebar_selected_bar: Color32::from_rgb(245, 168, 66),
                sidebar_sel_grad: [
                    Color32::from_rgb(52, 38, 30),
                    Color32::from_rgb(64, 44, 34),
                ],
                chat_bg: Color32::from_rgb(24, 18, 16),
                chat_bg_grad: [
                    Color32::from_rgb(22, 17, 15),
                    Color32::from_rgb(26, 20, 18),
                    Color32::from_rgb(30, 22, 20),
                ],
                header_bg: Color32::from_rgb(30, 23, 20),
                composer_bg: Color32::from_rgb(32, 25, 22),
                card_bg: Color32::from_rgb(40, 32, 28),
                input_bg: Color32::from_rgb(26, 20, 18),
                border: Color32::from_rgb(70, 56, 48),
                surface_glass: Color32::from_rgba_unmultiplied(30, 23, 20, 240),
                shadow_color: Color32::from_rgba_unmultiplied(10, 6, 4, 90),
                text_primary: Color32::from_rgb(246, 236, 226),
                text_muted: Color32::from_rgb(194, 174, 160),
                accent: Color32::from_rgb(245, 168, 66),
                accent_grad: [
                    Color32::from_rgb(245, 168, 66),
                    Color32::from_rgb(232, 134, 74),
                ],
                accent_fg: Color32::from_rgb(24, 16, 10),
                self_bubble_bg: Color32::from_rgb(64, 42, 30),
                self_bubble_grad: [
                    Color32::from_rgb(60, 40, 28),
                    Color32::from_rgb(72, 46, 32),
                    Color32::from_rgb(62, 42, 38),
                ],
                self_bubble_border: Color32::from_rgb(124, 86, 62),
                self_bubble_text: Color32::from_rgb(250, 242, 234),
                self_bubble_meta: Color32::from_rgb(210, 184, 164),
                peer_bubble_bg: Color32::from_rgb(40, 32, 28),
                peer_bubble_border: Color32::from_rgb(72, 58, 50),
                peer_bubble_text: Color32::from_rgb(246, 236, 226),
                peer_bubble_meta: Color32::from_rgb(194, 174, 160),
                quote_bg: Color32::from_rgb(52, 40, 34),
                quote_bar: Color32::from_rgb(245, 168, 66),
                badge_bg: Color32::from_rgb(245, 168, 66),
                badge_fg: Color32::from_rgb(24, 16, 10),
                online_dot: Color32::from_rgb(110, 224, 160),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 12,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::CatppuccinMocha => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(17, 17, 27),
                rail_grad: [
                    Color32::from_rgb(17, 17, 27),
                    Color32::from_rgb(24, 24, 37),
                    Color32::from_rgb(30, 30, 46),
                ],
                rail_icon_fg: Color32::from_rgb(186, 194, 222),
                rail_icon_hover_bg: Color32::from_rgb(49, 50, 68),
                rail_icon_active_bg: Color32::from_rgb(137, 180, 250),
                rail_icon_active_fg: Color32::from_rgb(17, 17, 27),
                sidebar_bg: Color32::from_rgb(24, 24, 37),
                sidebar_item_hover: Color32::from_rgb(40, 41, 58),
                sidebar_item_selected: Color32::from_rgb(49, 50, 74),
                sidebar_selected_bar: Color32::from_rgb(180, 190, 254),
                sidebar_sel_grad: [
                    Color32::from_rgb(47, 48, 72),
                    Color32::from_rgb(56, 52, 82),
                ],
                chat_bg: Color32::from_rgb(24, 24, 37),
                chat_bg_grad: [
                    Color32::from_rgb(22, 22, 35),
                    Color32::from_rgb(27, 27, 42),
                    Color32::from_rgb(30, 30, 46),
                ],
                header_bg: Color32::from_rgb(30, 30, 46),
                composer_bg: Color32::from_rgb(30, 30, 46),
                card_bg: Color32::from_rgb(42, 43, 60),
                input_bg: Color32::from_rgb(24, 24, 37),
                border: Color32::from_rgb(69, 71, 90),
                surface_glass: Color32::from_rgba_unmultiplied(30, 30, 46, 238),
                shadow_color: Color32::from_rgba_unmultiplied(8, 8, 16, 88),
                text_primary: Color32::from_rgb(205, 214, 244),
                text_muted: Color32::from_rgb(166, 173, 200),
                accent: Color32::from_rgb(137, 180, 250),
                accent_grad: [
                    Color32::from_rgb(137, 180, 250),
                    Color32::from_rgb(203, 166, 247),
                ],
                accent_fg: Color32::from_rgb(17, 17, 27),
                self_bubble_bg: Color32::from_rgb(54, 46, 86),
                self_bubble_grad: [
                    Color32::from_rgb(52, 46, 84),
                    Color32::from_rgb(62, 50, 92),
                    Color32::from_rgb(46, 56, 92),
                ],
                self_bubble_border: Color32::from_rgb(108, 100, 158),
                self_bubble_text: Color32::from_rgb(226, 232, 252),
                self_bubble_meta: Color32::from_rgb(176, 184, 224),
                peer_bubble_bg: Color32::from_rgb(42, 43, 60),
                peer_bubble_border: Color32::from_rgb(69, 71, 90),
                peer_bubble_text: Color32::from_rgb(205, 214, 244),
                peer_bubble_meta: Color32::from_rgb(166, 173, 200),
                quote_bg: Color32::from_rgb(49, 50, 68),
                quote_bar: Color32::from_rgb(203, 166, 247),
                badge_bg: Color32::from_rgb(243, 139, 168),
                badge_fg: Color32::from_rgb(17, 17, 27),
                online_dot: Color32::from_rgb(166, 227, 161),
                warn_fg: Color32::from_rgb(249, 226, 175),
                error_fg: Color32::from_rgb(243, 139, 168),
                window_radius: 12,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 14,
            },
            ThemePreset::RosePine => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(25, 23, 36),
                rail_grad: [
                    Color32::from_rgb(25, 23, 36),
                    Color32::from_rgb(31, 29, 46),
                    Color32::from_rgb(38, 35, 58),
                ],
                rail_icon_fg: Color32::from_rgb(212, 208, 232),
                rail_icon_hover_bg: Color32::from_rgb(46, 43, 70),
                rail_icon_active_bg: Color32::from_rgb(235, 188, 186),
                rail_icon_active_fg: Color32::from_rgb(25, 23, 36),
                sidebar_bg: Color32::from_rgb(31, 29, 46),
                sidebar_item_hover: Color32::from_rgb(42, 40, 62),
                sidebar_item_selected: Color32::from_rgb(56, 48, 76),
                sidebar_selected_bar: Color32::from_rgb(235, 188, 186),
                sidebar_sel_grad: [
                    Color32::from_rgb(52, 44, 72),
                    Color32::from_rgb(64, 48, 74),
                ],
                chat_bg: Color32::from_rgb(25, 23, 36),
                chat_bg_grad: [
                    Color32::from_rgb(25, 23, 36),
                    Color32::from_rgb(30, 27, 44),
                    Color32::from_rgb(34, 29, 48),
                ],
                header_bg: Color32::from_rgb(31, 29, 46),
                composer_bg: Color32::from_rgb(33, 31, 50),
                card_bg: Color32::from_rgb(38, 35, 58),
                input_bg: Color32::from_rgb(26, 24, 38),
                border: Color32::from_rgb(68, 64, 94),
                surface_glass: Color32::from_rgba_unmultiplied(31, 29, 46, 240),
                shadow_color: Color32::from_rgba_unmultiplied(10, 8, 18, 90),
                text_primary: Color32::from_rgb(224, 222, 244),
                text_muted: Color32::from_rgb(162, 158, 192),
                accent: Color32::from_rgb(235, 188, 186),
                accent_grad: [
                    Color32::from_rgb(235, 188, 186),
                    Color32::from_rgb(196, 167, 231),
                ],
                accent_fg: Color32::from_rgb(25, 23, 36),
                self_bubble_bg: Color32::from_rgb(56, 44, 76),
                self_bubble_grad: [
                    Color32::from_rgb(54, 42, 74),
                    Color32::from_rgb(66, 46, 78),
                    Color32::from_rgb(48, 50, 82),
                ],
                self_bubble_border: Color32::from_rgb(118, 96, 138),
                self_bubble_text: Color32::from_rgb(238, 234, 248),
                self_bubble_meta: Color32::from_rgb(184, 174, 208),
                peer_bubble_bg: Color32::from_rgb(38, 35, 58),
                peer_bubble_border: Color32::from_rgb(68, 64, 94),
                peer_bubble_text: Color32::from_rgb(224, 222, 244),
                peer_bubble_meta: Color32::from_rgb(162, 158, 192),
                quote_bg: Color32::from_rgb(48, 44, 70),
                quote_bar: Color32::from_rgb(196, 167, 231),
                badge_bg: Color32::from_rgb(235, 111, 146),
                badge_fg: Color32::from_rgb(25, 23, 36),
                online_dot: Color32::from_rgb(156, 207, 216),
                warn_fg: Color32::from_rgb(246, 193, 119),
                error_fg: Color32::from_rgb(235, 111, 146),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 9,
                bubble_radius: 14,
            },
            ThemePreset::DraculaVelvet => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(30, 32, 44),
                rail_grad: [
                    Color32::from_rgb(28, 30, 42),
                    Color32::from_rgb(33, 35, 48),
                    Color32::from_rgb(38, 38, 54),
                ],
                rail_icon_fg: Color32::from_rgb(224, 226, 240),
                rail_icon_hover_bg: Color32::from_rgb(52, 55, 74),
                rail_icon_active_bg: Color32::from_rgb(189, 147, 249),
                rail_icon_active_fg: Color32::from_rgb(24, 25, 34),
                sidebar_bg: Color32::from_rgb(34, 36, 48),
                sidebar_item_hover: Color32::from_rgb(46, 49, 66),
                sidebar_item_selected: Color32::from_rgb(58, 56, 86),
                sidebar_selected_bar: Color32::from_rgb(189, 147, 249),
                sidebar_sel_grad: [
                    Color32::from_rgb(54, 52, 82),
                    Color32::from_rgb(66, 56, 88),
                ],
                chat_bg: Color32::from_rgb(30, 32, 44),
                chat_bg_grad: [
                    Color32::from_rgb(28, 30, 42),
                    Color32::from_rgb(32, 34, 47),
                    Color32::from_rgb(36, 35, 52),
                ],
                header_bg: Color32::from_rgb(36, 38, 52),
                composer_bg: Color32::from_rgb(38, 40, 54),
                card_bg: Color32::from_rgb(46, 49, 66),
                input_bg: Color32::from_rgb(30, 32, 44),
                border: Color32::from_rgb(74, 78, 102),
                surface_glass: Color32::from_rgba_unmultiplied(36, 38, 52, 240),
                shadow_color: Color32::from_rgba_unmultiplied(10, 10, 18, 90),
                text_primary: Color32::from_rgb(248, 248, 242),
                text_muted: Color32::from_rgb(168, 176, 212),
                accent: Color32::from_rgb(189, 147, 249),
                accent_grad: [
                    Color32::from_rgb(189, 147, 249),
                    Color32::from_rgb(255, 121, 198),
                ],
                accent_fg: Color32::from_rgb(24, 25, 34),
                self_bubble_bg: Color32::from_rgb(62, 52, 98),
                self_bubble_grad: [
                    Color32::from_rgb(60, 50, 94),
                    Color32::from_rgb(72, 54, 104),
                    Color32::from_rgb(54, 62, 102),
                ],
                self_bubble_border: Color32::from_rgb(122, 102, 174),
                self_bubble_text: Color32::from_rgb(248, 248, 252),
                self_bubble_meta: Color32::from_rgb(196, 188, 232),
                peer_bubble_bg: Color32::from_rgb(46, 49, 66),
                peer_bubble_border: Color32::from_rgb(76, 80, 106),
                peer_bubble_text: Color32::from_rgb(248, 248, 242),
                peer_bubble_meta: Color32::from_rgb(168, 176, 212),
                quote_bg: Color32::from_rgb(56, 58, 78),
                quote_bar: Color32::from_rgb(139, 233, 253),
                badge_bg: Color32::from_rgb(255, 121, 198),
                badge_fg: Color32::from_rgb(24, 25, 34),
                online_dot: Color32::from_rgb(80, 250, 123),
                warn_fg: Color32::from_rgb(241, 250, 140),
                error_fg: Color32::from_rgb(255, 121, 140),
                window_radius: 12,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::SynthwaveSunset => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(22, 13, 38),
                rail_grad: [
                    Color32::from_rgb(20, 11, 34),
                    Color32::from_rgb(28, 15, 46),
                    Color32::from_rgb(36, 18, 52),
                ],
                rail_icon_fg: Color32::from_rgb(240, 216, 252),
                rail_icon_hover_bg: Color32::from_rgb(52, 26, 74),
                rail_icon_active_bg: Color32::from_rgb(244, 114, 182),
                rail_icon_active_fg: Color32::from_rgb(22, 10, 32),
                sidebar_bg: Color32::from_rgb(26, 15, 44),
                sidebar_item_hover: Color32::from_rgb(40, 24, 64),
                sidebar_item_selected: Color32::from_rgb(58, 28, 82),
                sidebar_selected_bar: Color32::from_rgb(244, 114, 182),
                sidebar_sel_grad: [
                    Color32::from_rgb(56, 26, 78),
                    Color32::from_rgb(68, 30, 82),
                ],
                chat_bg: Color32::from_rgb(20, 12, 34),
                chat_bg_grad: [
                    Color32::from_rgb(19, 11, 32),
                    Color32::from_rgb(26, 14, 42),
                    Color32::from_rgb(34, 16, 48),
                ],
                header_bg: Color32::from_rgb(28, 16, 46),
                composer_bg: Color32::from_rgb(30, 17, 50),
                card_bg: Color32::from_rgb(38, 22, 62),
                input_bg: Color32::from_rgb(22, 13, 38),
                border: Color32::from_rgb(84, 48, 118),
                surface_glass: Color32::from_rgba_unmultiplied(28, 16, 46, 240),
                shadow_color: Color32::from_rgba_unmultiplied(12, 4, 22, 95),
                text_primary: Color32::from_rgb(250, 236, 255),
                text_muted: Color32::from_rgb(200, 168, 226),
                accent: Color32::from_rgb(244, 114, 182),
                accent_grad: [
                    Color32::from_rgb(244, 114, 182),
                    Color32::from_rgb(251, 146, 60),
                ],
                accent_fg: Color32::from_rgb(22, 10, 32),
                self_bubble_bg: Color32::from_rgb(72, 26, 86),
                self_bubble_grad: [
                    Color32::from_rgb(70, 26, 84),
                    Color32::from_rgb(86, 30, 92),
                    Color32::from_rgb(56, 36, 98),
                ],
                self_bubble_border: Color32::from_rgb(152, 66, 164),
                self_bubble_text: Color32::from_rgb(252, 242, 255),
                self_bubble_meta: Color32::from_rgb(224, 182, 236),
                peer_bubble_bg: Color32::from_rgb(38, 22, 62),
                peer_bubble_border: Color32::from_rgb(88, 52, 124),
                peer_bubble_text: Color32::from_rgb(250, 236, 255),
                peer_bubble_meta: Color32::from_rgb(200, 168, 226),
                quote_bg: Color32::from_rgb(52, 28, 76),
                quote_bar: Color32::from_rgb(56, 189, 248),
                badge_bg: Color32::from_rgb(251, 146, 60),
                badge_fg: Color32::from_rgb(24, 10, 16),
                online_dot: Color32::from_rgb(56, 189, 248),
                warn_fg: Color32::from_rgb(253, 224, 71),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 12,
                card_radius: 12,
                widget_radius: 8,
                bubble_radius: 12,
            },
            ThemePreset::CyberAmber => ThemeSpec {
                is_dark: true,
                has_prism_accents: true,
                has_gradients: true,
                rail_bg: Color32::from_rgb(20, 20, 22),
                rail_grad: [
                    Color32::from_rgb(18, 18, 20),
                    Color32::from_rgb(22, 22, 25),
                    Color32::from_rgb(28, 25, 22),
                ],
                rail_icon_fg: Color32::from_rgb(236, 218, 180),
                rail_icon_hover_bg: Color32::from_rgb(44, 40, 34),
                rail_icon_active_bg: Color32::from_rgb(245, 166, 35),
                rail_icon_active_fg: Color32::from_rgb(18, 14, 6),
                sidebar_bg: Color32::from_rgb(22, 22, 25),
                sidebar_item_hover: Color32::from_rgb(34, 33, 36),
                sidebar_item_selected: Color32::from_rgb(52, 42, 24),
                sidebar_selected_bar: Color32::from_rgb(245, 166, 35),
                sidebar_sel_grad: [
                    Color32::from_rgb(48, 38, 22),
                    Color32::from_rgb(58, 44, 24),
                ],
                chat_bg: Color32::from_rgb(18, 18, 20),
                chat_bg_grad: [
                    Color32::from_rgb(16, 16, 18),
                    Color32::from_rgb(20, 20, 22),
                    Color32::from_rgb(25, 23, 20),
                ],
                header_bg: Color32::from_rgb(24, 24, 27),
                composer_bg: Color32::from_rgb(26, 26, 29),
                card_bg: Color32::from_rgb(33, 33, 36),
                input_bg: Color32::from_rgb(20, 20, 22),
                border: Color32::from_rgb(66, 60, 48),
                surface_glass: Color32::from_rgba_unmultiplied(24, 24, 27, 242),
                shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 100),
                text_primary: Color32::from_rgb(252, 242, 218),
                text_muted: Color32::from_rgb(198, 178, 140),
                accent: Color32::from_rgb(245, 166, 35),
                accent_grad: [
                    Color32::from_rgb(245, 166, 35),
                    Color32::from_rgb(251, 191, 36),
                ],
                accent_fg: Color32::from_rgb(18, 14, 6),
                self_bubble_bg: Color32::from_rgb(66, 46, 18),
                self_bubble_grad: [
                    Color32::from_rgb(62, 44, 18),
                    Color32::from_rgb(74, 52, 20),
                    Color32::from_rgb(56, 44, 26),
                ],
                self_bubble_border: Color32::from_rgb(154, 108, 36),
                self_bubble_text: Color32::from_rgb(255, 248, 232),
                self_bubble_meta: Color32::from_rgb(226, 196, 140),
                peer_bubble_bg: Color32::from_rgb(33, 33, 36),
                peer_bubble_border: Color32::from_rgb(66, 60, 48),
                peer_bubble_text: Color32::from_rgb(252, 242, 218),
                peer_bubble_meta: Color32::from_rgb(198, 178, 140),
                quote_bg: Color32::from_rgb(44, 40, 32),
                quote_bar: Color32::from_rgb(245, 166, 35),
                badge_bg: Color32::from_rgb(245, 166, 35),
                badge_fg: Color32::from_rgb(18, 14, 6),
                online_dot: Color32::from_rgb(74, 222, 128),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 10,
                card_radius: 10,
                widget_radius: 6,
                bubble_radius: 10,
            },
            ThemePreset::OceanAbyss => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(9, 24, 40),
                rail_grad: [
                    Color32::from_rgb(8, 22, 38),
                    Color32::from_rgb(12, 29, 48),
                    Color32::from_rgb(14, 34, 54),
                ],
                rail_icon_fg: Color32::from_rgb(196, 228, 248),
                rail_icon_hover_bg: Color32::from_rgb(20, 48, 76),
                rail_icon_active_bg: Color32::from_rgb(56, 189, 248),
                rail_icon_active_fg: Color32::from_rgb(8, 22, 38),
                sidebar_bg: Color32::from_rgb(12, 30, 49),
                sidebar_item_hover: Color32::from_rgb(20, 46, 72),
                sidebar_item_selected: Color32::from_rgb(22, 56, 88),
                sidebar_selected_bar: Color32::from_rgb(56, 189, 248),
                sidebar_sel_grad: [
                    Color32::from_rgb(20, 54, 86),
                    Color32::from_rgb(24, 64, 96),
                ],
                chat_bg: Color32::from_rgb(10, 25, 42),
                chat_bg_grad: [
                    Color32::from_rgb(9, 22, 38),
                    Color32::from_rgb(12, 29, 48),
                    Color32::from_rgb(15, 35, 56),
                ],
                header_bg: Color32::from_rgb(13, 32, 52),
                composer_bg: Color32::from_rgb(14, 34, 56),
                card_bg: Color32::from_rgb(19, 42, 66),
                input_bg: Color32::from_rgb(11, 27, 44),
                border: Color32::from_rgb(36, 72, 108),
                surface_glass: Color32::from_rgba_unmultiplied(13, 32, 52, 240),
                shadow_color: Color32::from_rgba_unmultiplied(4, 10, 20, 92),
                text_primary: Color32::from_rgb(230, 244, 255),
                text_muted: Color32::from_rgb(150, 188, 220),
                accent: Color32::from_rgb(56, 189, 248),
                accent_grad: [
                    Color32::from_rgb(56, 189, 248),
                    Color32::from_rgb(45, 212, 191),
                ],
                accent_fg: Color32::from_rgb(8, 22, 38),
                self_bubble_bg: Color32::from_rgb(16, 56, 92),
                self_bubble_grad: [
                    Color32::from_rgb(16, 54, 88),
                    Color32::from_rgb(18, 66, 102),
                    Color32::from_rgb(18, 74, 98),
                ],
                self_bubble_border: Color32::from_rgb(44, 118, 166),
                self_bubble_text: Color32::from_rgb(236, 248, 255),
                self_bubble_meta: Color32::from_rgb(166, 212, 242),
                peer_bubble_bg: Color32::from_rgb(19, 42, 66),
                peer_bubble_border: Color32::from_rgb(38, 76, 112),
                peer_bubble_text: Color32::from_rgb(230, 244, 255),
                peer_bubble_meta: Color32::from_rgb(150, 188, 220),
                quote_bg: Color32::from_rgb(24, 52, 80),
                quote_bar: Color32::from_rgb(56, 189, 248),
                badge_bg: Color32::from_rgb(56, 189, 248),
                badge_fg: Color32::from_rgb(8, 22, 38),
                online_dot: Color32::from_rgb(52, 211, 153),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 9,
                bubble_radius: 14,
            },
            ThemePreset::AuroraBorealis => ThemeSpec {
                is_dark: true,
                has_prism_accents: true,
                has_gradients: true,
                rail_bg: Color32::from_rgb(12, 28, 36),
                rail_grad: [
                    Color32::from_rgb(11, 26, 34),
                    Color32::from_rgb(14, 32, 42),
                    Color32::from_rgb(22, 28, 50),
                ],
                rail_icon_fg: Color32::from_rgb(200, 236, 232),
                rail_icon_hover_bg: Color32::from_rgb(26, 52, 64),
                rail_icon_active_bg: Color32::from_rgb(45, 212, 191),
                rail_icon_active_fg: Color32::from_rgb(10, 24, 28),
                sidebar_bg: Color32::from_rgb(15, 33, 42),
                sidebar_item_hover: Color32::from_rgb(24, 49, 60),
                sidebar_item_selected: Color32::from_rgb(24, 58, 70),
                sidebar_selected_bar: Color32::from_rgb(45, 212, 191),
                sidebar_sel_grad: [
                    Color32::from_rgb(22, 56, 66),
                    Color32::from_rgb(36, 50, 78),
                ],
                chat_bg: Color32::from_rgb(12, 28, 36),
                chat_bg_grad: [
                    Color32::from_rgb(11, 26, 34),
                    Color32::from_rgb(14, 34, 44),
                    Color32::from_rgb(24, 30, 54),
                ],
                header_bg: Color32::from_rgb(16, 35, 45),
                composer_bg: Color32::from_rgb(17, 37, 48),
                card_bg: Color32::from_rgb(22, 46, 58),
                input_bg: Color32::from_rgb(13, 30, 39),
                border: Color32::from_rgb(42, 78, 94),
                surface_glass: Color32::from_rgba_unmultiplied(16, 35, 45, 240),
                shadow_color: Color32::from_rgba_unmultiplied(6, 14, 20, 92),
                text_primary: Color32::from_rgb(232, 248, 246),
                text_muted: Color32::from_rgb(154, 194, 192),
                accent: Color32::from_rgb(45, 212, 191),
                accent_grad: [
                    Color32::from_rgb(45, 212, 191),
                    Color32::from_rgb(129, 140, 248),
                ],
                accent_fg: Color32::from_rgb(10, 24, 28),
                self_bubble_bg: Color32::from_rgb(18, 62, 68),
                self_bubble_grad: [
                    Color32::from_rgb(18, 60, 66),
                    Color32::from_rgb(22, 66, 82),
                    Color32::from_rgb(38, 52, 90),
                ],
                self_bubble_border: Color32::from_rgb(54, 134, 136),
                self_bubble_text: Color32::from_rgb(238, 252, 250),
                self_bubble_meta: Color32::from_rgb(170, 218, 216),
                peer_bubble_bg: Color32::from_rgb(22, 46, 58),
                peer_bubble_border: Color32::from_rgb(44, 82, 98),
                peer_bubble_text: Color32::from_rgb(232, 248, 246),
                peer_bubble_meta: Color32::from_rgb(154, 194, 192),
                quote_bg: Color32::from_rgb(28, 56, 70),
                quote_bar: Color32::from_rgb(45, 212, 191),
                badge_bg: Color32::from_rgb(167, 139, 250),
                badge_fg: Color32::from_rgb(18, 12, 34),
                online_dot: Color32::from_rgb(52, 211, 153),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(251, 113, 133),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 9,
                bubble_radius: 14,
            },
            ThemePreset::CrimsonVelvet => ThemeSpec {
                is_dark: true,
                has_prism_accents: false,
                has_gradients: true,
                rail_bg: Color32::from_rgb(30, 14, 22),
                rail_grad: [
                    Color32::from_rgb(28, 12, 20),
                    Color32::from_rgb(34, 16, 24),
                    Color32::from_rgb(38, 18, 30),
                ],
                rail_icon_fg: Color32::from_rgb(240, 208, 218),
                rail_icon_hover_bg: Color32::from_rgb(56, 26, 40),
                rail_icon_active_bg: Color32::from_rgb(251, 113, 133),
                rail_icon_active_fg: Color32::from_rgb(28, 10, 16),
                sidebar_bg: Color32::from_rgb(34, 17, 25),
                sidebar_item_hover: Color32::from_rgb(48, 24, 35),
                sidebar_item_selected: Color32::from_rgb(68, 28, 44),
                sidebar_selected_bar: Color32::from_rgb(251, 113, 133),
                sidebar_sel_grad: [
                    Color32::from_rgb(64, 26, 42),
                    Color32::from_rgb(76, 30, 50),
                ],
                chat_bg: Color32::from_rgb(28, 14, 20),
                chat_bg_grad: [
                    Color32::from_rgb(26, 12, 18),
                    Color32::from_rgb(32, 16, 23),
                    Color32::from_rgb(36, 17, 28),
                ],
                header_bg: Color32::from_rgb(36, 18, 26),
                composer_bg: Color32::from_rgb(38, 19, 28),
                card_bg: Color32::from_rgb(48, 24, 34),
                input_bg: Color32::from_rgb(30, 15, 22),
                border: Color32::from_rgb(88, 46, 62),
                surface_glass: Color32::from_rgba_unmultiplied(36, 18, 26, 240),
                shadow_color: Color32::from_rgba_unmultiplied(16, 4, 10, 92),
                text_primary: Color32::from_rgb(252, 236, 242),
                text_muted: Color32::from_rgb(206, 166, 180),
                accent: Color32::from_rgb(251, 113, 133),
                accent_grad: [
                    Color32::from_rgb(251, 113, 133),
                    Color32::from_rgb(244, 114, 182),
                ],
                accent_fg: Color32::from_rgb(28, 10, 16),
                self_bubble_bg: Color32::from_rgb(78, 26, 46),
                self_bubble_grad: [
                    Color32::from_rgb(76, 25, 44),
                    Color32::from_rgb(88, 28, 54),
                    Color32::from_rgb(66, 28, 62),
                ],
                self_bubble_border: Color32::from_rgb(152, 62, 92),
                self_bubble_text: Color32::from_rgb(254, 242, 246),
                self_bubble_meta: Color32::from_rgb(226, 178, 196),
                peer_bubble_bg: Color32::from_rgb(48, 24, 34),
                peer_bubble_border: Color32::from_rgb(90, 48, 64),
                peer_bubble_text: Color32::from_rgb(252, 236, 242),
                peer_bubble_meta: Color32::from_rgb(206, 166, 180),
                quote_bg: Color32::from_rgb(60, 30, 42),
                quote_bar: Color32::from_rgb(251, 113, 133),
                badge_bg: Color32::from_rgb(251, 113, 133),
                badge_fg: Color32::from_rgb(28, 10, 16),
                online_dot: Color32::from_rgb(52, 211, 153),
                warn_fg: Color32::from_rgb(251, 191, 36),
                error_fg: Color32::from_rgb(253, 164, 175),
                window_radius: 14,
                card_radius: 12,
                widget_radius: 9,
                bubble_radius: 14,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeOverride {
    pub accent_rgb: Option<[u8; 3]>,
    pub self_bubble_rgb: Option<[u8; 3]>,
    pub chat_bg_rgb: Option<[u8; 3]>,
    pub sidebar_bg_rgb: Option<[u8; 3]>,
    pub use_gradients: Option<bool>,
    pub prism_accents: Option<bool>,
    pub bubble_radius: Option<u8>,
    pub card_radius: Option<u8>,
    pub shadow_strength_pct: Option<u8>,
}

impl ThemeOverride {
    pub fn is_empty(&self) -> bool {
        self.accent_rgb.is_none()
            && self.self_bubble_rgb.is_none()
            && self.chat_bg_rgb.is_none()
            && self.sidebar_bg_rgb.is_none()
            && self.use_gradients.is_none()
            && self.prism_accents.is_none()
            && self.bubble_radius.is_none()
            && self.card_radius.is_none()
            && self.shadow_strength_pct.is_none()
    }

    pub fn sanitized(mut self) -> Self {
        self.bubble_radius = self.bubble_radius.map(|v| v.min(24));
        self.card_radius = self.card_radius.map(|v| v.min(20));
        self.shadow_strength_pct = self.shadow_strength_pct.map(|v| v.min(150));
        self
    }

    pub fn to_share_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(&self.clone().sanitized())
            .map_err(|e| format!("Không xuất được JSON theme: {e}"))
    }

    pub fn from_share_json(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Hãy dán JSON cấu hình theme vào ô nhập trước.".to_string());
        }
        let parsed = serde_json::from_str::<Self>(trimmed)
            .map_err(|e| format!("JSON theme không hợp lệ: {e}"))?;
        Ok(parsed.sanitized())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeStore {
    pub active_preset: String,
    pub favorites: BTreeSet<String>,
    pub overrides: HashMap<String, ThemeOverride>,
}

impl Default for ThemeStore {
    fn default() -> Self {
        Self {
            active_preset: ThemePreset::PastelAura.id().to_string(),
            favorites: BTreeSet::new(),
            overrides: HashMap::new(),
        }
    }
}

impl ThemeStore {
    pub fn active(&self) -> ThemePreset {
        ThemePreset::from_id(&self.active_preset)
    }

    pub fn set_active(&mut self, preset: ThemePreset) {
        self.active_preset = preset.id().to_string();
    }

    pub fn override_for(&self, preset: ThemePreset) -> ThemeOverride {
        self.overrides
            .get(preset.id())
            .cloned()
            .unwrap_or_default()
            .sanitized()
    }

    pub fn has_override(&self, preset: ThemePreset) -> bool {
        self.overrides
            .get(preset.id())
            .is_some_and(|ov| !ov.is_empty())
    }

    pub fn set_override(&mut self, preset: ThemePreset, ov: ThemeOverride) {
        let clean = ov.sanitized();
        if clean.is_empty() {
            self.overrides.remove(preset.id());
        } else {
            self.overrides.insert(preset.id().to_string(), clean);
        }
    }

    pub fn reset_override(&mut self, preset: ThemePreset) {
        self.overrides.remove(preset.id());
    }

    pub fn is_favorite(&self, preset: ThemePreset) -> bool {
        self.favorites.contains(preset.id())
    }

    pub fn toggle_favorite(&mut self, preset: ThemePreset) -> bool {
        let id = preset.id();
        if self.favorites.contains(id) {
            self.favorites.remove(id);
            false
        } else {
            self.favorites.insert(id.to_string());
            true
        }
    }

    pub fn resolved_spec(&self, preset: ThemePreset) -> ThemeSpec {
        let base = preset.spec();
        if let Some(ov) = self.overrides.get(preset.id()) {
            base.apply_override(ov)
        } else {
            base
        }
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        if let Ok(raw) = std::fs::read_to_string(dir.join(THEME_STORE_FILE_NAME)) {
            if let Ok(mut store) = serde_json::from_str::<Self>(&raw) {
                store.active_preset = ThemePreset::from_id(&store.active_preset).id().to_string();
                store.overrides.retain(|k, v| {
                    ThemePreset::from_id(k).id() == k.as_str() && !v.is_empty()
                });
                return store;
            }
        }
        let legacy = ThemePreset::load_from_dir(dir);
        Self {
            active_preset: legacy.id().to_string(),
            favorites: BTreeSet::new(),
            overrides: HashMap::new(),
        }
    }

    pub fn save_to_dir(&self, dir: &Path) {
        let _ = std::fs::create_dir_all(dir);
        let mut clean = self.clone();
        clean.active_preset = self.active().id().to_string();
        clean.overrides.retain(|_, v| !v.is_empty());
        if let Ok(json) = serde_json::to_string_pretty(&clean) {
            let target = dir.join(THEME_STORE_FILE_NAME);
            let tmp = dir.join(format!("{THEME_STORE_FILE_NAME}.tmp"));
            if std::fs::write(&tmp, json.as_bytes()).is_ok() {
                if std::fs::rename(&tmp, &target).is_err() {
                    let _ = std::fs::write(&target, json.as_bytes());
                    let _ = std::fs::remove_file(&tmp);
                }
            } else {
                let _ = std::fs::write(&target, json.as_bytes());
            }
        }
        self.active().save_to_dir(dir);
    }

    pub fn load_saved() -> Self {
        Self::load_from_dir(&Storage::data_dir())
    }

    pub fn save(&self) {
        self.save_to_dir(&Storage::data_dir());
    }
}

#[inline]
fn rgb_color(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

#[inline]
fn blend_rgb(a: Color32, b: Color32, t: f32) -> Color32 {
    let k = t.clamp(0.0, 1.0);
    let inv = 1.0 - k;
    Color32::from_rgb(
        ((a.r() as f32) * inv + (b.r() as f32) * k).round().clamp(0.0, 255.0) as u8,
        ((a.g() as f32) * inv + (b.g() as f32) * k).round().clamp(0.0, 255.0) as u8,
        ((a.b() as f32) * inv + (b.b() as f32) * k).round().clamp(0.0, 255.0) as u8,
    )
}

#[inline]
fn shift_lightness(c: Color32, delta: f32) -> Color32 {
    if delta >= 0.0 {
        blend_rgb(c, Color32::WHITE, delta)
    } else {
        blend_rgb(c, Color32::BLACK, -delta)
    }
}

fn best_fg_on(bg: Color32) -> Color32 {
    let dark = Color32::from_rgb(8, 10, 16);
    if contrast_ratio(Color32::WHITE, bg) >= contrast_ratio(dark, bg) {
        Color32::WHITE
    } else {
        dark
    }
}

fn best_text_pair_on(bg: Color32) -> (Color32, Color32) {
    let dark = Color32::from_rgb(12, 16, 26);
    let light = Color32::from_rgb(246, 248, 254);
    let primary = if contrast_ratio(light, bg) >= contrast_ratio(dark, bg) {
        light
    } else {
        dark
    };
    let meta = blend_rgb(primary, bg, 0.24);
    (primary, meta)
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

    pub fn apply_override(&self, ov: &ThemeOverride) -> Self {
        let mut out = *self;
        let ov = ov.clone().sanitized();

        if let Some(flag) = ov.use_gradients {
            out.has_gradients = flag;
        }
        if let Some(flag) = ov.prism_accents {
            out.has_prism_accents = flag;
        }

        if let Some(accent_rgb) = ov.accent_rgb {
            let ac = rgb_color(accent_rgb);
            let ac_stop2 = shift_lightness(
                blend_rgb(ac, out.accent_grad[1], 0.35),
                if out.is_dark { 0.06 } else { -0.08 },
            );
            let fg1 = best_fg_on(ac);
            let fg = if contrast_ratio(fg1, ac_stop2) >= 4.5 {
                fg1
            } else {
                best_fg_on(ac_stop2)
            };
            out.accent = ac;
            out.accent_grad = [ac, ac_stop2];
            out.accent_fg = fg;
            out.sidebar_selected_bar = ac;
            out.quote_bar = ac;
            out.rail_icon_active_bg = ac;
            out.rail_icon_active_fg = best_fg_on(ac);
        }

        if let Some(chat_rgb) = ov.chat_bg_rgb {
            let bg = rgb_color(chat_rgb);
            let dark_bg = relative_luminance(bg) < 0.179;
            out.is_dark = dark_bg;
            let s0 = if dark_bg {
                shift_lightness(bg, -0.08)
            } else {
                shift_lightness(bg, 0.08)
            };
            let s2 = if dark_bg {
                shift_lightness(blend_rgb(bg, out.accent, 0.08), 0.05)
            } else {
                shift_lightness(blend_rgb(bg, out.accent, 0.06), -0.04)
            };
            out.chat_bg = bg;
            out.chat_bg_grad = [s0, bg, s2];
            let (p, m) = best_text_pair_on(bg);
            if contrast_ratio(out.text_primary, bg) < 4.5 {
                out.text_primary = p;
            }
            if contrast_ratio(out.text_muted, bg) < 3.5 {
                out.text_muted = m;
            }
            if dark_bg {
                out.header_bg = shift_lightness(bg, 0.06);
                out.composer_bg = shift_lightness(bg, 0.08);
                out.card_bg = shift_lightness(bg, 0.12);
                out.input_bg = shift_lightness(bg, 0.03);
                out.peer_bubble_bg = out.card_bg;
                out.peer_bubble_border = shift_lightness(bg, 0.22);
                out.border = shift_lightness(bg, 0.20);
                out.surface_glass =
                    Color32::from_rgba_unmultiplied(out.header_bg.r(), out.header_bg.g(), out.header_bg.b(), 240);
                out.shadow_color = Color32::from_rgba_unmultiplied(6, 8, 16, 90);
            } else {
                out.header_bg = shift_lightness(bg, 0.35);
                out.composer_bg = shift_lightness(bg, 0.45);
                out.card_bg = Color32::WHITE;
                out.input_bg = shift_lightness(bg, -0.05);
                out.peer_bubble_bg = Color32::WHITE;
                out.peer_bubble_border = shift_lightness(bg, -0.14);
                out.border = shift_lightness(bg, -0.14);
                out.surface_glass =
                    Color32::from_rgba_unmultiplied(out.header_bg.r(), out.header_bg.g(), out.header_bg.b(), 242);
                out.shadow_color = Color32::from_rgba_unmultiplied(40, 48, 72, 20);
            }
            let (cp, cm) = best_text_pair_on(out.peer_bubble_bg);
            if contrast_ratio(out.peer_bubble_text, out.peer_bubble_bg) < 4.5 {
                out.peer_bubble_text = cp;
            }
            if contrast_ratio(out.peer_bubble_meta, out.peer_bubble_bg) < 3.5 {
                out.peer_bubble_meta = cm;
            }
        }

        if let Some(sb_rgb) = ov.sidebar_bg_rgb {
            let sb = rgb_color(sb_rgb);
            let dark_sb = relative_luminance(sb) < 0.179;
            out.sidebar_bg = sb;
            out.sidebar_item_hover = if dark_sb {
                shift_lightness(sb, 0.07)
            } else {
                shift_lightness(sb, -0.05)
            };
            out.sidebar_item_selected = if dark_sb {
                blend_rgb(shift_lightness(sb, 0.12), out.accent, 0.18)
            } else {
                blend_rgb(shift_lightness(sb, -0.08), out.accent, 0.14)
            };
            out.sidebar_sel_grad = [
                out.sidebar_item_selected,
                blend_rgb(out.sidebar_item_selected, out.accent, 0.10),
            ];
            out.rail_bg = if dark_sb {
                shift_lightness(sb, -0.04)
            } else {
                shift_lightness(sb, -0.06)
            };
            out.rail_grad = [
                shift_lightness(out.rail_bg, -0.03),
                out.rail_bg,
                blend_rgb(out.rail_bg, out.accent, 0.08),
            ];
            out.rail_icon_fg = if relative_luminance(out.rail_bg) < 0.179 {
                Color32::from_rgb(220, 226, 240)
            } else {
                Color32::from_rgb(32, 42, 62)
            };
            out.rail_icon_hover_bg = if dark_sb {
                shift_lightness(out.rail_bg, 0.10)
            } else {
                shift_lightness(out.rail_bg, -0.10)
            };
        }

        if let Some(self_rgb) = ov.self_bubble_rgb {
            let sb = rgb_color(self_rgb);
            let dark_sb = relative_luminance(sb) < 0.179;
            let g0 = if dark_sb {
                shift_lightness(sb, -0.06)
            } else {
                shift_lightness(sb, 0.08)
            };
            let g2 = if dark_sb {
                shift_lightness(blend_rgb(sb, out.accent, 0.16), 0.06)
            } else {
                blend_rgb(shift_lightness(sb, -0.05), out.accent, 0.12)
            };
            out.self_bubble_bg = sb;
            out.self_bubble_grad = [g0, sb, g2];
            out.self_bubble_border = if dark_sb {
                shift_lightness(sb, 0.22)
            } else {
                shift_lightness(sb, -0.16)
            };
            let (st, sm) = best_text_pair_on(sb);
            out.self_bubble_text = st;
            out.self_bubble_meta = sm;
        }

        if let Some(br) = ov.bubble_radius {
            out.bubble_radius = br;
        }
        if let Some(cr) = ov.card_radius {
            out.card_radius = cr;
            out.window_radius = (cr.saturating_add(2)).min(22);
            out.widget_radius = cr.saturating_sub(2).max(2);
        }
        if let Some(pct) = ov.shadow_strength_pct {
            let scaled = ((out.shadow_color.a() as u16) * u16::from(pct) / 100).min(255) as u8;
            out.shadow_color = Color32::from_rgba_unmultiplied(
                out.shadow_color.r(),
                out.shadow_color.g(),
                out.shadow_color.b(),
                scaled,
            );
        }
        out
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

/// Paints a miniature 3-pane LVZ preview card thumbnail from any resolved `ThemeSpec`.
pub fn paint_theme_preview_spec(painter: &Painter, rect: Rect, t: ThemeSpec, selected: bool) {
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
        assert_eq!(ThemePreset::ALL.len(), 24);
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
        for &preset in &ThemePreset::ALL {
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

    #[test]
    fn theme_store_per_preset_overrides_favorites_contrast_and_json_roundtrip() {
        let mut store = ThemeStore::default();
        assert_eq!(store.active(), ThemePreset::PastelAura);

        // Customize PastelAura with extreme bright yellow bubble & custom radius without touching ObsidianPrism
        store.set_override(
            ThemePreset::PastelAura,
            ThemeOverride {
                accent_rgb: Some([250, 240, 80]),
                self_bubble_rgb: Some([255, 244, 110]),
                bubble_radius: Some(22),
                shadow_strength_pct: Some(50),
                ..Default::default()
            },
        );
        store.set_override(
            ThemePreset::ObsidianPrism,
            ThemeOverride {
                self_bubble_rgb: Some([12, 14, 18]),
                use_gradients: Some(false),
                prism_accents: Some(false),
                ..Default::default()
            },
        );
        assert!(store.has_override(ThemePreset::PastelAura));
        assert!(store.has_override(ThemePreset::ObsidianPrism));

        let aura_spec = store.resolved_spec(ThemePreset::PastelAura);
        assert_eq!(aura_spec.bubble_radius, 22);
        assert!(contrast_ratio(aura_spec.accent_fg, aura_spec.accent) >= 4.5);
        assert!(contrast_ratio(aura_spec.self_bubble_text, aura_spec.self_bubble_bg) >= 4.5);
        assert!(contrast_ratio(aura_spec.self_bubble_meta, aura_spec.self_bubble_bg) >= 3.5);

        let prism_spec = store.resolved_spec(ThemePreset::ObsidianPrism);
        assert!(!prism_spec.has_gradients);
        assert!(!prism_spec.has_prism_accents);
        assert!(contrast_ratio(prism_spec.self_bubble_text, prism_spec.self_bubble_bg) >= 4.5);

        // Favorites toggle & active switch
        assert!(store.toggle_favorite(ThemePreset::SakuraBlush));
        assert!(store.is_favorite(ThemePreset::SakuraBlush));
        store.set_active(ThemePreset::SakuraBlush);

        // Persistence roundtrip on disk + reset isolation
        let tmp = std::env::temp_dir().join(format!("lvz_theme_store_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        store.save_to_dir(&tmp);
        let reloaded = ThemeStore::load_from_dir(&tmp);
        assert_eq!(reloaded.active(), ThemePreset::SakuraBlush);
        assert!(reloaded.is_favorite(ThemePreset::SakuraBlush));
        assert_eq!(reloaded.override_for(ThemePreset::PastelAura).bubble_radius, Some(22));
        assert_eq!(reloaded.override_for(ThemePreset::ObsidianPrism).prism_accents, Some(false));

        // JSON share export/import
        let share_json = reloaded.override_for(ThemePreset::PastelAura).to_share_json().unwrap();
        let imported = ThemeOverride::from_share_json(&share_json).unwrap();
        assert_eq!(imported, reloaded.override_for(ThemePreset::PastelAura));
        assert!(ThemeOverride::from_share_json("{bad").is_err());

        // Resetting one preset does not erase other presets' overrides
        let mut edited = reloaded;
        edited.reset_override(ThemePreset::PastelAura);
        assert!(!edited.has_override(ThemePreset::PastelAura));
        assert!(edited.has_override(ThemePreset::ObsidianPrism));

        // Legacy migration fallback when theme_store.json is absent
        let legacy_dir = tmp.join("legacy");
        ThemePreset::TokyoNight.save_to_dir(&legacy_dir);
        let migrated = ThemeStore::load_from_dir(&legacy_dir);
        assert_eq!(migrated.active(), ThemePreset::TokyoNight);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
