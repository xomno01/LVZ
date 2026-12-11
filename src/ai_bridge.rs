//! Host-side manager & JSON-lines RPC bridge for the optional `LVZ-AI.exe` companion add-on.
//! Keeps AI runtime completely decoupled from core `LVZ.exe` and `LVZ-Setup` installers.

use crate::models::{AiAddonAssetInfo, AiAddonSettings, AiCitation, AiModelItem, ChatMessage};
use crate::storage::Storage;
use crate::updater::{
    check_latest_release, download_verified_github_pe, fetch_latest_release_json,
    has_pe_mz_header, is_allowed_github_url, parse_semver, parse_sha256_digest,
    VerifiedDownloadTarget,
};
use crate::win_native::{dpapi_protect, dpapi_unprotect, CallJobObject};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_AI_ADDON_BYTES: u64 = 64 * 1024 * 1024;
const AI_CONFIG_FILENAME: &str = "ai_config.json";
const AI_ADDON_EXE_NAME: &str = "LVZ-AI.exe";

#[derive(Debug, Clone)]
pub enum AiBridgeEvent {
    #[allow(dead_code)]
    Ready(String),
    #[allow(dead_code)]
    Configured,
    ModelsLoaded {
        req_id: u64,
        models: Vec<AiModelItem>,
    },
    ModelsError {
        req_id: u64,
        error: String,
    },
    TaskStatus {
        req_id: u64,
        message: String,
    },
    TaskDelta {
        req_id: u64,
        delta: String,
    },
    TaskDone {
        req_id: u64,
        text: String,
        citations: Vec<AiCitation>,
        image_path: String,
        file_path: String,
        file_name: String,
        file_size: u64,
    },
    TaskError {
        req_id: u64,
        error: String,
    },
    Log(String),
    Exited(String),
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(default)]
struct StoredAiConfigFile {
    enabled: bool,
    base_url: String,
    api_key_dpapi_b64: String,
    model: String,
    wire_api: String,
    custom_headers: Vec<(String, String)>,
    web_search: bool,
    image_generation: bool,
    prompt_dismissed: bool,
    custom_addon_path: String,
    installed_version: String,
}

fn writable_addons_dir() -> PathBuf {
    let preferred = Storage::root_data_dir().join("addons");
    if std::fs::create_dir_all(&preferred).is_ok() {
        return preferred;
    }
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        let fallback = PathBuf::from(lad).join("LVZ").join("addons");
        let _ = std::fs::create_dir_all(&fallback);
        return fallback;
    }
    preferred
}

pub fn ai_outputs_dir() -> PathBuf {
    Storage::data_dir().join("ai_outputs")
}

pub fn installed_addon_target_path() -> PathBuf {
    writable_addons_dir().join(AI_ADDON_EXE_NAME)
}

fn candidate_addon_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    dirs.push(Storage::root_data_dir().join("addons"));
    if let Some(lad) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(lad).join("LVZ").join("addons"));
    }
    dirs
}

pub fn find_adjacent_ai_addon_exe() -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok()?;
    let exe_dir = exe_path.parent()?;
    let adj = exe_dir.join(AI_ADDON_EXE_NAME);
    if adj.is_file() && has_pe_mz_header(&adj) {
        Some(adj)
    } else {
        None
    }
}

pub fn locate_ai_addon_exe(settings: &AiAddonSettings) -> Option<PathBuf> {
    let custom = settings.custom_addon_path.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if p.is_file() && has_pe_mz_header(&p) {
            return Some(p);
        }
    }
    for dir in candidate_addon_dirs() {
        let candidate = dir.join(AI_ADDON_EXE_NAME);
        if candidate.is_file() && has_pe_mz_header(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn config_file_paths_for_read() -> Vec<PathBuf> {
    candidate_addon_dirs()
        .into_iter()
        .map(|d| d.join(AI_CONFIG_FILENAME))
        .collect()
}

pub fn load_ai_settings_from(path: &Path) -> AiAddonSettings {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return AiAddonSettings::default();
    };
    let Ok(stored) = serde_json::from_str::<StoredAiConfigFile>(&raw) else {
        return AiAddonSettings::default();
    };
    let mut settings = AiAddonSettings {
        enabled: stored.enabled,
        base_url: if stored.base_url.trim().is_empty() {
            AiAddonSettings::default().base_url
        } else {
            stored.base_url.trim().to_string()
        },
        api_key: String::new(),
        model: if stored.model.trim().is_empty() {
            AiAddonSettings::default().model
        } else {
            stored.model.trim().to_string()
        },
        wire_api: if stored.wire_api.trim().is_empty() {
            "responses".to_string()
        } else {
            stored.wire_api.trim().to_string()
        },
        custom_headers: stored.custom_headers,
        web_search: stored.web_search,
        image_generation: stored.image_generation,
        prompt_dismissed: stored.prompt_dismissed,
        custom_addon_path: stored.custom_addon_path,
        installed_version: stored.installed_version,
    };
    if !stored.api_key_dpapi_b64.trim().is_empty() {
        if let Ok(blob) = B64.decode(stored.api_key_dpapi_b64.trim()) {
            if let Ok(plain) = dpapi_unprotect(&blob) {
                if let Ok(s) = String::from_utf8(plain) {
                    settings.api_key = s;
                }
            }
        }
    }
    settings
}

pub fn load_ai_settings() -> AiAddonSettings {
    for p in config_file_paths_for_read() {
        if p.is_file() {
            return load_ai_settings_from(&p);
        }
    }
    AiAddonSettings::default()
}

pub fn save_ai_settings_to(path: &Path, settings: &AiAddonSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Không thể tạo thư mục cấu hình AI: {e}"))?;
    }
    let key_b64 = if settings.api_key.trim().is_empty() {
        String::new()
    } else {
        let protected = dpapi_protect(settings.api_key.trim().as_bytes())
            .map_err(|e| format!("Lỗi mã hóa API key bằng Windows DPAPI: {e}"))?;
        B64.encode(protected)
    };
    let stored = StoredAiConfigFile {
        enabled: settings.enabled,
        base_url: settings.base_url.trim().to_string(),
        api_key_dpapi_b64: key_b64,
        model: settings.model.trim().to_string(),
        wire_api: settings.wire_api.trim().to_string(),
        custom_headers: settings.custom_headers.clone(),
        web_search: settings.web_search,
        image_generation: settings.image_generation,
        prompt_dismissed: settings.prompt_dismissed,
        custom_addon_path: settings.custom_addon_path.trim().to_string(),
        installed_version: settings.installed_version.trim().to_string(),
    };
    let json = serde_json::to_string_pretty(&stored)
        .map_err(|e| format!("Lỗi tuần tự hóa cấu hình AI: {e}"))?;
    std::fs::write(path, json.as_bytes())
        .map_err(|e| format!("Không thể lưu tệp cấu hình AI: {e}"))?;
    Ok(())
}

pub fn save_ai_settings(settings: &AiAddonSettings) -> Result<(), String> {
    let path = writable_addons_dir().join(AI_CONFIG_FILENAME);
    save_ai_settings_to(&path, settings)
}

pub fn parse_ai_addon_from_release_json(
    json_text: &str,
) -> Result<Option<AiAddonAssetInfo>, String> {
    let v: Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Dữ liệu phát hành GitHub không hợp lệ: {e}"))?;
    if v.get("draft").and_then(|x| x.as_bool()).unwrap_or(false)
        || v.get("prerelease")
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
    {
        return Ok(None);
    }
    let tag_name = v
        .get("tag_name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let version = if let Some((maj, min, pat)) = parse_semver(&tag_name) {
        format!("{maj}.{min}.{pat}")
    } else {
        tag_name.trim_start_matches(['v', 'V']).to_string()
    };
    let Some(assets) = v.get("assets").and_then(|x| x.as_array()) else {
        return Ok(None);
    };

    let exact_lower = format!("lvz-ai-{version}-x64.exe");
    let asset = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .is_some_and(|n| n.trim().eq_ignore_ascii_case(&exact_lower))
        })
        .or_else(|| {
            assets.iter().find(|a| {
                a.get("name").and_then(|n| n.as_str()).is_some_and(|n| {
                    let lower = n.trim().to_ascii_lowercase();
                    lower.starts_with("lvz-ai-") && lower.ends_with(".exe")
                })
            })
        });
    let Some(asset) = asset else {
        return Ok(None);
    };
    let asset_name = asset
        .get("name")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let download_url = asset
        .get("browser_download_url")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !is_allowed_github_url(&download_url) {
        return Err("URL tải gói LVZ-AI không thuộc tên miền GitHub hợp lệ.".to_string());
    }
    let asset_size = asset.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
    if asset_size == 0 || asset_size > MAX_AI_ADDON_BYTES {
        return Err(format!(
            "Kích thước gói {asset_name} không hợp lệ ({asset_size} bytes)."
        ));
    }
    let sha256_hex = asset
        .get("digest")
        .and_then(|x| x.as_str())
        .and_then(parse_sha256_digest);

    Ok(Some(AiAddonAssetInfo {
        version,
        tag_name,
        asset_name,
        download_url,
        asset_size,
        sha256_hex,
    }))
}

pub async fn discover_latest_ai_addon(
    http: &reqwest::Client,
) -> Result<Option<AiAddonAssetInfo>, String> {
    let json_text = fetch_latest_release_json(http).await?;
    // Warm release parser once silently when called only for addon discovery.
    let _ = &check_latest_release;
    parse_ai_addon_from_release_json(&json_text)
}

pub async fn download_and_install_ai_addon<F>(
    http: &reqwest::Client,
    asset: &AiAddonAssetInfo,
    cancelled: &AtomicBool,
    on_progress: F,
) -> Result<(PathBuf, bool), String>
where
    F: Fn(u64, u64) + Send,
{
    let dest_path = installed_addon_target_path();
    let target = VerifiedDownloadTarget {
        download_url: asset.download_url.clone(),
        final_path: dest_path,
        expected_size: asset.asset_size,
        sha256_hex: asset.sha256_hex.clone(),
    };
    download_verified_github_pe(http, &target, cancelled, on_progress).await
}

pub fn build_configure_rpc(settings: &AiAddonSettings) -> Value {
    json!({
        "cmd": "configure",
        "config": {
            "base_url": settings.base_url.trim(),
            "api_key": settings.api_key.trim(),
            "model": settings.model.trim(),
            "wire_api": settings.wire_api.trim(),
            "custom_headers": settings.custom_headers,
            "web_search": settings.web_search,
            "image_generation": settings.image_generation,
            "output_dir": ai_outputs_dir().to_string_lossy().to_string(),
        }
    })
}

pub fn format_zalo_messages_for_ai(msgs: &[ChatMessage]) -> Vec<Value> {
    msgs.iter()
        .map(|m| {
            let sender = if m.is_self {
                "Bạn".to_string()
            } else if !m.sender_name.trim().is_empty() {
                m.sender_name.trim().to_string()
            } else {
                m.sender_id.trim().to_string()
            };
            let ts_str = chrono::DateTime::from_timestamp_millis(m.timestamp_ms)
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%d/%m %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            json!({
                "sender": sender,
                "time": ts_str,
                "content": m.content,
            })
        })
        .collect()
}

pub struct AiBridge {
    event_tx: mpsc::UnboundedSender<AiBridgeEvent>,
    stdin_tx: Option<mpsc::UnboundedSender<String>>,
    job_guard: Option<CallJobObject>,
    running_path: Option<PathBuf>,
}

impl AiBridge {
    pub fn new(event_tx: mpsc::UnboundedSender<AiBridgeEvent>) -> Self {
        Self {
            event_tx,
            stdin_tx: None,
            job_guard: None,
            running_path: None,
        }
    }

    pub fn is_running(&self) -> bool {
        self.stdin_tx.is_some()
    }

    pub fn send_rpc(&self, val: &Value) -> Result<(), String> {
        let Some(tx) = &self.stdin_tx else {
            return Err("Gói Trợ lý AI chưa khởi động.".to_string());
        };
        let line = format!("{val}\n");
        tx.send(line)
            .map_err(|_| "Kết nối tới tiến trình LVZ-AI đã đóng.".to_string())
    }

    pub fn ensure_started(&mut self, addon_exe: &Path, settings: &AiAddonSettings) -> Result<(), String> {
        if self.stdin_tx.is_some()
            && self
                .running_path
                .as_ref()
                .is_some_and(|p| p == addon_exe)
        {
            return self.send_rpc(&build_configure_rpc(settings));
        }
        self.stop_immediate();

        if !addon_exe.is_file() || !has_pe_mz_header(addon_exe) {
            return Err(format!(
                "Không tìm thấy tệp thực thi LVZ-AI hợp lệ tại: {}",
                addon_exe.display()
            ));
        }

        let job = CallJobObject::new_kill_on_close()?;
        let mut cmd = Command::new(addon_exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Không khởi chạy được LVZ-AI.exe: {e}"))?;
        if let Some(raw_handle) = child.raw_handle() {
            job.assign_process_raw(raw_handle)?;
        }

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Không mở được stdin pipe tới LVZ-AI.exe.".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Không mở được stdout pipe từ LVZ-AI.exe.".to_string())?;

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        let ev_tx_err = self.event_tx.clone();
        tokio::spawn(async move {
            let mut writer = stdin;
            while let Some(line) = stdin_rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
            let _ = ev_tx_err;
        });

        let ev_tx_out = self.event_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(t) {
                    if let Some(ev) = parse_bridge_stdout_event(&val) {
                        let _ = ev_tx_out.send(ev);
                    }
                }
            }
            let status_msg = match child.wait().await {
                Ok(st) => format!("LVZ-AI đã dừng ({st})."),
                Err(e) => format!("LVZ-AI kết thúc ({e})."),
            };
            let _ = ev_tx_out.send(AiBridgeEvent::Exited(status_msg));
        });

        self.stdin_tx = Some(stdin_tx);
        self.job_guard = Some(job);
        self.running_path = Some(addon_exe.to_path_buf());
        self.send_rpc(&build_configure_rpc(settings))?;
        Ok(())
    }

    pub fn stop_immediate(&mut self) {
        if let Some(tx) = self.stdin_tx.take() {
            let _ = tx.send(format!("{}\n", json!({ "cmd": "shutdown" })));
        }
        self.job_guard.take();
        self.running_path = None;
    }

    pub async fn shutdown_async(&mut self) {
        if let Some(tx) = self.stdin_tx.take() {
            let _ = tx.send(format!("{}\n", json!({ "cmd": "shutdown" })));
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        self.job_guard.take();
        self.running_path = None;
    }
}

fn parse_bridge_stdout_event(val: &Value) -> Option<AiBridgeEvent> {
    let kind = val.get("type").and_then(|x| x.as_str())?;
    let req_id = val.get("req_id").and_then(|x| x.as_u64()).unwrap_or(0);
    match kind {
        "ready" => Some(AiBridgeEvent::Ready(
            val.get("version")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        )),
        "configured" => Some(AiBridgeEvent::Configured),
        "models" => {
            let models: Vec<AiModelItem> = val
                .get("models")
                .and_then(|m| m.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| {
                            let id = x.get("id")?.as_str()?.trim().to_string();
                            let display_name = x
                                .get("display_name")
                                .and_then(|d| d.as_str())
                                .unwrap_or(&id)
                                .to_string();
                            let owned_by = x
                                .get("owned_by")
                                .and_then(|o| o.as_str())
                                .unwrap_or("")
                                .to_string();
                            Some(AiModelItem {
                                id,
                                display_name,
                                owned_by,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(AiBridgeEvent::ModelsLoaded { req_id, models })
        }
        "models_error" => Some(AiBridgeEvent::ModelsError {
            req_id,
            error: val
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("Không thể tải danh sách model.")
                .to_string(),
        }),
        "task_status" => Some(AiBridgeEvent::TaskStatus {
            req_id,
            message: val
                .get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "task_delta" => Some(AiBridgeEvent::TaskDelta {
            req_id,
            delta: val
                .get("delta")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        }),
        "task_done" => {
            let text = val
                .get("text")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let citations: Vec<AiCitation> = val
                .get("citations")
                .and_then(|x| serde_json::from_value(x.clone()).ok())
                .unwrap_or_default();
            let image_path = val
                .get("image_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let file_path = val
                .get("file_path")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let file_name = val
                .get("file_name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let file_size = val.get("file_size").and_then(|x| x.as_u64()).unwrap_or(0);
            Some(AiBridgeEvent::TaskDone {
                req_id,
                text,
                citations,
                image_path,
                file_path,
                file_name,
                file_size,
            })
        }
        "task_error" => Some(AiBridgeEvent::TaskError {
            req_id,
            error: val
                .get("error")
                .and_then(|x| x.as_str())
                .unwrap_or("Yêu cầu AI thất bại.")
                .to_string(),
        }),
        "log" => Some(AiBridgeEvent::Log(
            val.get("message")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_ai_config_roundtrip_encrypts_api_key_on_disk() {
        let dir = std::env::temp_dir().join(format!("lvz_ai_cfg_test_{}", uuid::Uuid::new_v4()));
        let cfg_path = dir.join(AI_CONFIG_FILENAME);
        let original = AiAddonSettings {
            enabled: true,
            base_url: "https://api.example.com/v1".to_string(),
            api_key: "sk-unit-test-secret-key-123456".to_string(),
            model: "gpt-6.1-sol".to_string(),
            wire_api: "responses".to_string(),
            custom_headers: vec![("x-custom".to_string(), "val".to_string())],
            web_search: true,
            image_generation: true,
            prompt_dismissed: true,
            custom_addon_path: String::new(),
            installed_version: "0.12.0".to_string(),
        };
        save_ai_settings_to(&cfg_path, &original).expect("save dpapi config");

        let disk_text = std::fs::read_to_string(&cfg_path).expect("read saved config");
        assert!(
            !disk_text.contains("sk-unit-test-secret-key-123456"),
            "Plaintext API key must NEVER appear on disk!"
        );
        assert!(disk_text.contains("api_key_dpapi_b64"));

        let loaded = load_ai_settings_from(&cfg_path);
        assert_eq!(loaded.api_key, original.api_key);
        assert_eq!(loaded.model, "gpt-6.1-sol");
        assert_eq!(loaded.custom_headers, vec![("x-custom".to_string(), "val".to_string())]);
    }

    #[test]
    fn parse_ai_addon_from_release_json_finds_optional_addon_asset() {
        let json = r###"{
          "tag_name": "v0.12.0",
          "draft": false,
          "prerelease": false,
          "assets": [
            {
              "name": "LVZ-Setup-0.12.0-x64.exe",
              "size": 5600000,
              "browser_download_url": "https://github.com/xomno01/LVZ/releases/download/v0.12.0/LVZ-Setup-0.12.0-x64.exe"
            },
            {
              "name": "LVZ-AI-0.12.0-x64.exe",
              "size": 2400123,
              "digest": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
              "browser_download_url": "https://github.com/xomno01/LVZ/releases/download/v0.12.0/LVZ-AI-0.12.0-x64.exe"
            }
          ]
        }"###;

        let asset = parse_ai_addon_from_release_json(json)
            .expect("parse ok")
            .expect("found addon asset");
        assert_eq!(asset.version, "0.12.0");
        assert_eq!(asset.asset_name, "LVZ-AI-0.12.0-x64.exe");
        assert_eq!(asset.asset_size, 2400123);
        assert_eq!(
            asset.sha256_hex.as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
    }
}
