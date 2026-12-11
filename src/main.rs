//! Entry point for LVZ (Ultra-lightweight native Rust Zalo PC client).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai_bridge;
mod call_bridge;
mod config;
mod crypto;
mod map_view;
mod mobile_sync;
mod models;
mod pin_lock;
mod protocol;
mod ram_monitor;
mod storage;
mod theme;
mod ui;
mod updater;
mod url_guard;
mod win_emoji;
mod win_native;

use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use ui::ZaloNativeApp;

static PANIC_DIALOG_SHOWN: AtomicBool = AtomicBool::new(false);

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

fn append_profile_log(line: &str) -> std::path::PathBuf {
    let dir = storage::Storage::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let log_path = dir.join("zalo_native.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(file, "[{ts}] {line}");
    }
    log_path
}

fn format_panic_summary(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "Lỗi không xác định (non-string panic payload)".to_string()
    };
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    format!("Panic tại {location}: {payload}")
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let summary = format_panic_summary(info);
        let log_path = append_profile_log(&format!("[PANIC] {summary}"));
        win_native::cleanup_tray_icon_on_abort();
        if !PANIC_DIALOG_SHOWN.swap(true, Ordering::AcqRel) {
            let msg = format!(
                "LVZ gặp lỗi nghiêm trọng và phải đóng lại.\n\n{summary}\n\nChi tiết đã được ghi vào:\n{}",
                log_path.display()
            );
            win_native::show_error_dialog("LVZ — Lỗi nghiêm trọng", &msg);
        }
    }));
}

fn main() -> ExitCode {
    // 1. Harden dynamic DLL search order first (CWE-427 mitigation) before any shell/COM/GUI loads.
    win_native::harden_dll_search_order();

    // 2. Install panic hook so GUI-subsystem crashes log to disk, clean up tray icon, and notify user.
    install_panic_hook();

    // 3. Enforce per-profile single-instance Win32 named mutex before initializing UI or storage.
    let active_profile = storage::Storage::active_profile();
    let _instance_guard = match win_native::ProfileInstanceGuard::acquire(active_profile.as_deref()) {
        Ok(Some(guard)) => guard,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            let log_path = append_profile_log(&format!("[STARTUP] {err}"));
            let msg = format!(
                "LVZ không thể khởi tạo khóa phiên chạy đơn cho tài khoản này.\n\n{err}\n\nChi tiết: {}",
                log_path.display()
            );
            win_native::show_error_dialog("LVZ — Lỗi khởi chạy", &msg);
            return ExitCode::FAILURE;
        }
    };

    let initial_title = match active_profile {
        Some(p) => format!("LVZ [{p}]"),
        None => "LVZ".to_string(),
    };
    let pending_update: Arc<std::sync::Mutex<Option<updater::PendingUpdateLaunch>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pending_update_app = Arc::clone(&pending_update);
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1160.0, 740.0])
            .with_min_inner_size([780.0, 540.0])
            .with_title(initial_title.clone())
            .with_icon(Arc::new(build_app_icon())),
        ..Default::default()
    };

    if let Err(err) = eframe::run_native(
        &initial_title,
        native_options,
        Box::new(move |cc| Ok(Box::new(ZaloNativeApp::new(cc, pending_update_app)))),
    ) {
        let log_path = append_profile_log(&format!("[STARTUP] eframe::run_native failed: {err}"));
        let msg = format!(
            "LVZ không thể khởi tạo cửa sổ đồ họa (OpenGL/eframe).\n\n{err}\n\nChi tiết đã được ghi vào:\n{}",
            log_path.display()
        );
        win_native::show_error_dialog("LVZ — Không thể khởi chạy", &msg);
        return ExitCode::FAILURE;
    }

    // Release the per-profile single-instance Win32 mutex before launching the updater installer.
    drop(_instance_guard);

    if let Some(launch) = pending_update.lock().ok().and_then(|mut g| g.take()) {
        append_profile_log(&format!(
            "[UPDATE] Launching installer after clean exit: {} (mode={:?})",
            launch.installer_path.display(),
            launch.install_mode
        ));
        if let Err(err) = updater::launch_installer_after_exit(&launch) {
            let log_path = append_profile_log(&format!("[UPDATE] Launch failed: {err}"));
            let msg = format!(
                "Không thể tự khởi chạy bộ cài cập nhật:\n{err}\n\nFile cài đặt đã tải tại:\n{}\n\nLog: {}",
                launch.installer_path.display(),
                log_path.display()
            );
            win_native::show_error_dialog("LVZ — Lỗi cập nhật", &msg);
            return ExitCode::FAILURE;
        }
    }

    ExitCode::SUCCESS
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
