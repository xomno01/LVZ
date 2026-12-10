//! Entry point for LVZ (Ultra-lightweight native Rust Zalo PC client).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod crypto;
mod map_view;
mod mobile_sync;
mod models;
mod protocol;
mod ram_monitor;
mod storage;
mod theme;
mod ui;
mod url_guard;
mod win_emoji;
mod win_native;

use std::sync::Arc;
use ui::ZaloNativeApp;

fn build_app_icon() -> egui::IconData {
    let png_bytes = include_bytes!("../assets/lvz_logo.png");
    let img = image::load_from_memory(png_bytes)
        .expect("embedded assets/lvz_logo.png must decode")
        .resize_exact(64, 64, image::imageops::FilterType::Nearest)
        .to_rgba8();
    let (width, height) = (img.width(), img.height());
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn main() -> eframe::Result<()> {
    let initial_title = match storage::Storage::active_profile() {
        Some(p) => format!("LVZ [{p}]"),
        None => "LVZ".to_string(),
    };
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([780.0, 540.0])
            .with_title(initial_title.clone())
            .with_icon(Arc::new(build_app_icon())),
        ..Default::default()
    };

    eframe::run_native(
        &initial_title,
        native_options,
        Box::new(|cc| Ok(Box::new(ZaloNativeApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::build_app_icon;

    #[test]
    fn lvz_app_icon_decodes_64x64_rgba() {
        let icon = build_app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        let corner_alpha = icon.rgba[3];
        let opaque_count = icon
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 200)
            .count();
        assert_eq!(corner_alpha, 0, "rounded icon corner should be transparent");
        assert!(opaque_count > 1000, "icon should contain visible opaque pixels");
    }
}
