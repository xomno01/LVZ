//! Optional standalone AI Engine binary (`LVZ-AI.exe`) for LVZ.
//! Kept completely separate from core `LVZ.exe` and `LVZ-Setup` so users who do not install
//! or enable AI retain LVZ's ultra-lightweight footprint.
//! Communicates with LVZ over anonymous stdin/stdout JSON-lines pipes.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[path = "../ai_doc.rs"]
mod ai_doc;
#[path = "../url_guard.rs"]
mod url_guard;

use ai_doc::{
    chunk_text_preserving_paragraphs, extract_document, write_exported_file, ExportFormat,
    ExtractedDocument,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;

const LVZ_AI_VERSION: &str = env!("CARGO_PKG_VERSION");
const LVZ_AI_USER_AGENT: &str = concat!(
    "LVZ-AI/",
    env!("CARGO_PKG_VERSION"),
    " (Optional OpenAI Companion for LVZ; +https://github.com/xomno01/LVZ)"
);
const MAX_GENERATED_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_GEMINI_INLINE_BYTES: usize = 14 * 1024 * 1024;
const MAX_SSE_BODY_BYTES: usize = 32 * 1024 * 1024;
const DOC_CHUNK_CHARS: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WireApiMode {
    Responses,
    ChatCompletions,
    Gemini,
}

impl WireApiMode {
    fn from_config(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gemini" => Self::Gemini,
            "chat_completions" => Self::ChatCompletions,
            _ => Self::Responses,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct AiRuntimeConfig {
    base_url: String,
    api_key: String,
    model: String,
    wire_api: String,
    custom_headers: Vec<(String, String)>,
    web_search: bool,
    image_generation: bool,
    output_dir: String,
}

impl Default for AiRuntimeConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: String::new(),
            model: "gemini-4-hydrogen-medium".to_string(),
            wire_api: "responses".to_string(),
            custom_headers: Vec::new(),
            web_search: true,
            image_generation: true,
            output_dir: std::env::temp_dir()
                .join("LVZ-AI-Outputs")
                .to_string_lossy()
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct HistoryTurnInput {
    role: String,
    content: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ZaloContextMsgInput {
    sender: String,
    time: String,
    content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct AiCitationOut {
    title: String,
    url: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum RpcCommand {
    Configure {
        config: AiRuntimeConfig,
    },
    ListModels {
        req_id: u64,
    },
    RunTask {
        req_id: u64,
        mode: String,
        prompt: String,
        #[serde(default)]
        history: Vec<HistoryTurnInput>,
        #[serde(default)]
        attachment_path: Option<String>,
        #[serde(default)]
        target_lang: String,
        #[serde(default)]
        export_format: Option<String>,
        #[serde(default)]
        export_filename: Option<String>,
        #[serde(default)]
        conv_title: String,
        #[serde(default)]
        conv_messages: Vec<ZaloContextMsgInput>,
    },
    CancelTask {
        req_id: u64,
    },
    Shutdown,
}

#[derive(Default)]
struct ParsedResponseAccum {
    text: String,
    citations: Vec<AiCitationOut>,
    seen_urls: HashSet<String>,
    image_b64: Option<String>,
}

impl ParsedResponseAccum {
    fn has_content(&self) -> bool {
        !self.text.trim().is_empty()
            || self
                .image_b64
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || !self.citations.is_empty()
    }

    fn push_citation(&mut self, title: String, url: String) {
        let u = url.trim().to_string();
        if !url_guard::is_safe_http_url(&u) || !self.seen_urls.insert(u.clone()) {
            return;
        }
        let clean_title = if title.trim().is_empty() {
            u.clone()
        } else {
            title.trim().to_string()
        };
        self.citations.push(AiCitationOut {
            title: clean_title,
            url: u,
        });
    }
}

fn normalized_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let u = url::Url::parse(trimmed)
        .map_err(|_| "Base URL không hợp lệ (ví dụ chuẩn: https://api.openai.com/v1).".to_string())?;
    if !matches!(u.scheme(), "https" | "http") {
        return Err("Base URL chỉ hỗ trợ giao thức https:// hoặc http://.".to_string());
    }
    if u.scheme() == "http" {
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        let is_local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1");
        if !is_local {
            return Err("Kết nối tới máy chủ từ xa bắt buộc dùng HTTPS.".to_string());
        }
    }
    Ok(trimmed.to_string())
}

fn build_http_client(timeout_secs: u64) -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static(LVZ_AI_USER_AGENT),
    );
    let mut builder = reqwest::Client::builder()
        .default_headers(headers)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs));
    if let Ok(cert_path) = std::env::var("SSL_CERT_FILE") {
        if let Ok(pem) = std::fs::read(&cert_path) {
            if let Ok(cert) = reqwest::Certificate::from_pem(&pem) {
                builder = builder.add_root_certificate(cert);
            }
        }
    }
    builder.build().expect("lvz-ai reqwest client")
}

fn apply_auth_headers(
    mut req: reqwest::RequestBuilder,
    cfg: &AiRuntimeConfig,
) -> Result<reqwest::RequestBuilder, String> {
    let key = cfg.api_key.trim();
    if key.is_empty() {
        return Err(
            "Chưa có API key. Hãy mở Cài đặt AI trong LVZ để nhập API key trước khi sử dụng."
                .to_string(),
        );
    }
    let wire_mode = WireApiMode::from_config(&cfg.wire_api);
    let uses_bearer = wire_mode != WireApiMode::Gemini || key.starts_with("ya29.");
    if uses_bearer {
        req = req.bearer_auth(key);
    } else {
        req = req.header("x-goog-api-key", key);
    }
    for (k, v) in &cfg.custom_headers {
        let kn = k.trim();
        let vn = v.trim();
        if kn.is_empty() {
            continue;
        }
        if uses_bearer && kn.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if !uses_bearer && kn.eq_ignore_ascii_case("x-goog-api-key") {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(kn.as_bytes()),
            reqwest::header::HeaderValue::from_str(vn),
        ) {
            req = req.header(name, val);
        }
    }
    Ok(req)
}

fn extract_json_error_fields(val: &Value) -> (&str, &str, &str) {
    let root = val.as_array().and_then(|a| a.first()).unwrap_or(val);
    let err_obj = root
        .get("error")
        .filter(|e| !e.is_null())
        .or_else(|| {
            root.get("response")
                .and_then(|r| r.get("error"))
                .filter(|e| !e.is_null())
        })
        .unwrap_or(root);
    let code = err_obj
        .get("code")
        .and_then(|x| x.as_str())
        .or_else(|| err_obj.get("status").and_then(|x| x.as_str()))
        .unwrap_or("")
        .trim();
    let err_type = err_obj
        .get("type")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    let msg = err_obj
        .as_str()
        .or_else(|| err_obj.get("message").and_then(|x| x.as_str()))
        .or_else(|| err_obj.get("msg").and_then(|x| x.as_str()))
        .or_else(|| err_obj.get("detail").and_then(|x| x.as_str()))
        .or_else(|| {
            root.get("message")
                .or_else(|| root.get("msg"))
                .or_else(|| root.get("detail"))
                .and_then(|x| x.as_str())
        })
        .unwrap_or("")
        .trim();
    (code, err_type, msg)
}

fn has_client_not_allowed_marker(code: &str, err_type: &str, msg: &str, raw_body: &str) -> bool {
    code.eq_ignore_ascii_case("client_not_allowed")
        || err_type.eq_ignore_ascii_case("client_not_allowed")
        || msg.to_ascii_lowercase().contains("client_not_allowed")
        || raw_body.to_ascii_lowercase().contains("client_not_allowed")
}

fn is_coding_client_restriction(code: &str, err_type: &str, msg: &str, raw_body: &str) -> bool {
    if has_client_not_allowed_marker(code, err_type, msg, raw_body) {
        return true;
    }
    const CODING_CLIENT_MARKERS_CN: &[&str] = &[
        "仅支持编程客户端",
        "只支持编程客户端",
        "仅限编程客户端",
        "仅允许编程客户端",
        "只允许编程客户端",
        "僅支援編程客戶端",
        "僅限編程客戶端",
    ];
    const CODING_CLIENT_MARKERS_EN: &[&str] = &[
        "only coding clients",
        "coding clients only",
        "only supports coding clients",
        "only support coding clients",
        "coding cli only",
        "only coding cli",
        "only permits coding",
    ];
    for candidate in [msg, raw_body] {
        if candidate.is_empty() {
            continue;
        }
        if CODING_CLIENT_MARKERS_CN.iter().any(|m| candidate.contains(m)) {
            return true;
        }
        let lower = candidate.to_ascii_lowercase();
        if CODING_CLIENT_MARKERS_EN.iter().any(|m| lower.contains(m)) {
            return true;
        }
    }
    false
}

fn format_coding_client_restriction(
    status: Option<reqwest::StatusCode>,
    has_code_tag: bool,
) -> String {
    let reason_tag = match (status, has_code_tag) {
        (Some(s), true) => format!("HTTP {} client_not_allowed", s.as_u16()),
        (Some(s), false) => format!("HTTP {}", s.as_u16()),
        (None, true) => "client_not_allowed".to_string(),
        (None, false) => "coding CLI only".to_string(),
    };
    format!(
        "Máy chủ / API gateway bạn đang dùng chỉ cho phép các công cụ coding CLI (như Codex, Claude Code, Cursor...) và từ chối ứng dụng desktop ({reason_tag}). LVZ không giả mạo danh tính hay header client để vượt chính sách máy chủ. Vui lòng mở Cài đặt AI và đổi Base URL cùng API key sang nhà cung cấp cho phép ứng dụng desktop gọi trực tiếp như: OpenAI chính chủ (https://api.openai.com/v1), OpenRouter (https://openrouter.ai/api/v1), Gemini tương thích OpenAI (https://generativelanguage.googleapis.com/v1beta/openai), hoặc Ollama cục bộ (http://localhost:11434/v1)."
    )
}

fn extract_embedded_json_error(val: &Value) -> Option<String> {
    let root = val.as_array().and_then(|a| a.first()).unwrap_or(val);
    let has_err = root.get("error").is_some_and(|e| !e.is_null())
        || root
            .get("response")
            .and_then(|r| r.get("error"))
            .is_some_and(|e| !e.is_null());
    if !has_err {
        return None;
    }
    let (code, err_type, msg) = extract_json_error_fields(root);
    let raw = root.to_string();
    if is_coding_client_restriction(code, err_type, msg, &raw) {
        let has_code_tag = has_client_not_allowed_marker(code, err_type, msg, &raw);
        return Some(format_coding_client_restriction(None, has_code_tag));
    }
    if !msg.is_empty() {
        Some(msg.to_string())
    } else {
        Some(raw.chars().take(260).collect())
    }
}

pub fn format_api_error(status: reqwest::StatusCode, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let (code, err_type, msg) = parsed
        .as_ref()
        .map(extract_json_error_fields)
        .unwrap_or(("", "", ""));
    let detail_owned = if !msg.is_empty() {
        msg.to_string()
    } else {
        body.trim().chars().take(260).collect()
    };
    let detail = detail_owned.trim();

    if is_coding_client_restriction(code, err_type, msg, body) {
        let has_code_tag = has_client_not_allowed_marker(code, err_type, msg, body);
        return format_coding_client_restriction(Some(status), has_code_tag);
    }
    if detail.is_empty() {
        return match status.as_u16() {
            401 => "API key không hợp lệ hoặc đã hết hạn (HTTP 401). Máy chủ không trả về chi tiết lỗi; hãy kiểm tra lại API key hoặc Base URL trong Cài đặt AI.".to_string(),
            403 => "Không có quyền truy cập model/API (HTTP 403). Máy chủ từ chối yêu cầu mà không kèm nội dung chi tiết; hãy kiểm tra quyền API key hoặc cấu hình Base URL.".to_string(),
            404 => "Không tìm thấy endpoint hoặc model này trên máy chủ (HTTP 404). Máy chủ không trả về nội dung chi tiết; hãy kiểm tra lại Base URL và tên model.".to_string(),
            429 => "Vượt giới hạn tần suất hoặc hết quota API (HTTP 429). Máy chủ không trả về nội dung chi tiết; hãy thử lại sau hoặc kiểm tra hạn mức tài khoản.".to_string(),
            502..=504 => format!(
                "Gateway hoặc máy chủ upstream tạm thời không khả dụng (HTTP {status}, phản hồi rỗng). Vui lòng thử lại sau hoặc kiểm tra trạng thái dịch vụ/Base URL."
            ),
            _ => format!("Lỗi API HTTP {status} (máy chủ trả về phản hồi rỗng)."),
        };
    }
    match status.as_u16() {
        401 => format!("API key không hợp lệ hoặc đã hết hạn (HTTP 401): {detail}"),
        403 => format!("Không có quyền truy cập model/API (HTTP 403): {detail}"),
        404 => format!("Không tìm thấy endpoint hoặc model này trên máy chủ (HTTP 404): {detail}"),
        429 => format!("Vượt giới hạn tần suất hoặc hết quota API (HTTP 429): {detail}"),
        502..=504 => format!("Gateway hoặc máy chủ upstream tạm thời lỗi (HTTP {status}): {detail}"),
        _ => format!("Lỗi API HTTP {status}: {detail}"),
    }
}

pub fn parse_models_catalog(json_text: &str) -> Result<Vec<Value>, String> {
    if json_text.trim().is_empty() {
        return Err("Máy chủ trả về danh sách model rỗng (HTTP 200).".to_string());
    }
    let v: Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Danh sách model trả về không phải JSON hợp lệ: {e}"))?;
    if v.get("data").is_none() && !v.is_array() {
        if let Some(err_msg) = extract_embedded_json_error(&v) {
            return Err(err_msg);
        }
    }
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let arr = v
        .get("data")
        .and_then(|d| d.as_array())
        .or_else(|| v.as_array())
        .ok_or_else(|| "Phản hồi /models thiếu mảng `data`.".to_string())?;
    for entry in arr {
        let Some(id) = entry.get("id").and_then(|x| x.as_str()).map(str::trim) else {
            continue;
        };
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let display_name = entry
            .get("display_name")
            .and_then(|x| x.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(id);
        let owned_by = entry
            .get("owned_by")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        items.push(json!({
            "id": id,
            "display_name": display_name,
            "owned_by": owned_by,
        }));
    }
    items.sort_by(|a, b| {
        a.get("id")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .cmp(b.get("id").and_then(|x| x.as_str()).unwrap_or(""))
    });
    Ok(items)
}

fn clean_gemini_model_id(raw: &str) -> &str {
    let t = raw.trim();
    t.strip_prefix("models/").unwrap_or(t).trim()
}

fn gemini_model_sort_key(id: &str) -> (u8, String) {
    let lower = id.to_ascii_lowercase();
    let tier = if lower.starts_with("gemini-3") {
        0
    } else if lower.starts_with("gemini-2.5") {
        1
    } else if lower.starts_with("gemini-") {
        2
    } else if lower.starts_with("imagen-") {
        3
    } else {
        4
    };
    (tier, lower)
}

pub fn parse_gemini_models_catalog(json_text: &str) -> Result<Vec<Value>, String> {
    if json_text.trim().is_empty() {
        return Err("Máy chủ Gemini trả về danh sách model rỗng (HTTP 200).".to_string());
    }
    let v: Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Danh sách model Gemini trả về không phải JSON hợp lệ: {e}"))?;
    if v.get("models").is_none() {
        if let Some(err_msg) = extract_embedded_json_error(&v) {
            return Err(err_msg);
        }
        return Err("Phản hồi /models của Gemini thiếu mảng `models`.".to_string());
    }
    let arr = v
        .get("models")
        .and_then(|d| d.as_array())
        .ok_or_else(|| "Phản hồi /models của Gemini có trường `models` không hợp lệ.".to_string())?;
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    for entry in arr {
        let Some(raw_name) = entry.get("name").and_then(|x| x.as_str()).map(str::trim) else {
            continue;
        };
        let id = clean_gemini_model_id(raw_name);
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        if let Some(methods) = entry
            .get("supportedGenerationMethods")
            .and_then(|x| x.as_array())
        {
            let supports_gen_or_predict = methods.iter().any(|m| {
                m.as_str().is_some_and(|s| {
                    let t = s.trim();
                    t.eq_ignore_ascii_case("generateContent")
                        || t.eq_ignore_ascii_case("predict")
                })
            });
            if !supports_gen_or_predict {
                continue;
            }
        }
        let display_name = entry
            .get("displayName")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let owned_by = entry
            .get("owned_by")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("google");
        items.push(json!({
            "id": id,
            "display_name": display_name,
            "owned_by": owned_by,
        }));
    }
    items.sort_by(|a, b| {
        let ida = a.get("id").and_then(|x| x.as_str()).unwrap_or("");
        let idb = b.get("id").and_then(|x| x.as_str()).unwrap_or("");
        gemini_model_sort_key(ida).cmp(&gemini_model_sort_key(idb))
    });
    Ok(items)
}

async fn fetch_models_catalog(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
) -> Result<Vec<Value>, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let url = format!("{base}/models");
    let req = apply_auth_headers(http.get(&url), cfg)?;
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể tải danh sách models: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format_api_error(status, &body));
    }
    match WireApiMode::from_config(&cfg.wire_api) {
        WireApiMode::Gemini => parse_gemini_models_catalog(&body),
        WireApiMode::Responses | WireApiMode::ChatCompletions => parse_models_catalog(&body),
    }
}

fn process_responses_json_event(
    val: &Value,
    accum: &mut ParsedResponseAccum,
    on_delta: &mut dyn FnMut(&str),
) -> Result<bool, String> {
    let ev_type = val.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match ev_type {
        "response.output_text.delta" => {
            if let Some(d) = val.get("delta").and_then(|x| x.as_str()) {
                if !d.is_empty() {
                    accum.text.push_str(d);
                    on_delta(d);
                }
            }
        }
        "response.output_text.annotation.added" => {
            if let Some(ann) = val.get("annotation") {
                extract_annotation(ann, accum);
            }
        }
        "response.image_generation_call.partial_image" => {
            if let Some(b64) = val.get("partial_image_b64").and_then(|x| x.as_str()) {
                if !b64.trim().is_empty() {
                    accum.image_b64 = Some(b64.trim().to_string());
                }
            }
        }
        "response.output_item.done" => {
            if let Some(item) = val.get("item") {
                extract_response_output_item(item, accum, on_delta, accum.text.is_empty());
            }
        }
        "response.completed" => {
            if let Some(resp) = val.get("response") {
                extract_completed_response(resp, accum, on_delta);
            }
            return Ok(true);
        }
        "response.failed" | "error" => {
            if let Some(err_msg) = extract_embedded_json_error(val) {
                return Err(err_msg);
            }
            return Err("Yêu cầu OpenAI Responses thất bại.".to_string());
        }
        _ => {
            if ev_type.is_empty() {
                if let Some(err_msg) = extract_embedded_json_error(val) {
                    return Err(err_msg);
                }
            }
            // Non-streaming full Response object without SSE `type` discriminator
            if val.get("output").is_some() || val.get("output_text").is_some() {
                extract_completed_response(val, accum, on_delta);
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn extract_annotation(ann: &Value, accum: &mut ParsedResponseAccum) {
    let url = ann
        .get("url")
        .or_else(|| ann.get("url_citation").and_then(|c| c.get("url")))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let title = ann
        .get("title")
        .or_else(|| ann.get("url_citation").and_then(|c| c.get("title")))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if !url.is_empty() {
        accum.push_citation(title.to_string(), url.to_string());
    }
}

fn extract_response_output_item(
    item: &Value,
    accum: &mut ParsedResponseAccum,
    on_delta: &mut dyn FnMut(&str),
    emit_text_if_empty: bool,
) {
    let itype = item.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match itype {
        "image_generation_call" => {
            if let Some(b64) = item.get("result").and_then(|x| x.as_str()) {
                if !b64.trim().is_empty() {
                    accum.image_b64 = Some(b64.trim().to_string());
                }
            }
        }
        "message" => {
            if let Some(content) = item.get("content").and_then(|x| x.as_array()) {
                for part in content {
                    if let Some(anns) = part.get("annotations").and_then(|x| x.as_array()) {
                        for ann in anns {
                            extract_annotation(ann, accum);
                        }
                    }
                    if emit_text_if_empty {
                        if let Some(txt) = part.get("text").and_then(|x| x.as_str()) {
                            if !txt.is_empty() {
                                accum.text.push_str(txt);
                                on_delta(txt);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn extract_completed_response(
    resp: &Value,
    accum: &mut ParsedResponseAccum,
    on_delta: &mut dyn FnMut(&str),
) {
    let need_text = accum.text.is_empty();
    if let Some(arr) = resp.get("output").and_then(|x| x.as_array()) {
        for item in arr {
            extract_response_output_item(item, accum, on_delta, need_text);
        }
    }
    if accum.text.is_empty() {
        if let Some(txt) = resp.get("output_text").and_then(|x| x.as_str()) {
            if !txt.is_empty() {
                accum.text.push_str(txt);
                on_delta(txt);
            }
        }
    }
}

fn process_chat_completions_json_event(
    val: &Value,
    accum: &mut ParsedResponseAccum,
    on_delta: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if let Some(err_msg) = extract_embedded_json_error(val) {
        return Err(err_msg);
    }
    let Some(choices) = val.get("choices").and_then(|x| x.as_array()) else {
        return Ok(());
    };
    let Some(first) = choices.first() else {
        return Ok(());
    };
    if let Some(delta_txt) = first
        .get("delta")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
    {
        if !delta_txt.is_empty() {
            accum.text.push_str(delta_txt);
            on_delta(delta_txt);
        }
    } else if accum.text.is_empty() {
        if let Some(msg_txt) = first
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
        {
            if !msg_txt.is_empty() {
                accum.text.push_str(msg_txt);
                on_delta(msg_txt);
            }
        }
    }
    Ok(())
}

fn process_gemini_json_event(
    val: &Value,
    accum: &mut ParsedResponseAccum,
    on_delta: &mut dyn FnMut(&str),
) -> Result<(), String> {
    if let Some(err_msg) = extract_embedded_json_error(val) {
        return Err(err_msg);
    }
    if let Some(arr) = val.as_array() {
        for item in arr {
            process_gemini_json_event(item, accum, on_delta)?;
        }
        return Ok(());
    }
    let candidates = val.get("candidates").and_then(|x| x.as_array());
    let Some(first) = candidates.and_then(|c| c.first()) else {
        if let Some(reason) = val
            .get("promptFeedback")
            .and_then(|p| p.get("blockReason"))
            .and_then(|r| r.as_str())
        {
            if !accum.has_content() {
                return Err(format!("Gemini đã chặn yêu cầu (blockReason: {reason})."));
            }
        }
        return Ok(());
    };

    if let Some(parts) = first
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
    {
        for part in parts {
            let is_thought = part
                .get("thought")
                .and_then(|t| t.as_bool())
                .unwrap_or(false);
            if !is_thought {
                if let Some(txt) = part.get("text").and_then(|x| x.as_str()) {
                    if !txt.is_empty() {
                        accum.text.push_str(txt);
                        on_delta(txt);
                    }
                }
            }
            if let Some(inline) = part
                .get("inlineData")
                .or_else(|| part.get("inline_data"))
            {
                if let Some(b64) = inline.get("data").and_then(|x| x.as_str()) {
                    let trimmed = b64.trim();
                    if !trimmed.is_empty() {
                        accum.image_b64 = Some(trimmed.to_string());
                    }
                }
            }
        }
    }

    if let Some(chunks) = first
        .get("groundingMetadata")
        .or_else(|| first.get("grounding_metadata"))
        .and_then(|gm| gm.get("groundingChunks").or_else(|| gm.get("grounding_chunks")))
        .and_then(|c| c.as_array())
    {
        for chunk in chunks {
            if let Some(web) = chunk.get("web") {
                let uri = web
                    .get("uri")
                    .or_else(|| web.get("url"))
                    .and_then(|u| u.as_str())
                    .unwrap_or("");
                let title = web
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                if !uri.trim().is_empty() {
                    accum.push_citation(title.to_string(), uri.to_string());
                }
            }
        }
    }

    Ok(())
}

struct SseParser {
    buf: Vec<u8>,
}

impl SseParser {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn push_and_drain<F>(&mut self, chunk: &[u8], mut on_data: F) -> Result<bool, String>
    where
        F: FnMut(&str) -> Result<bool, String>,
    {
        if self.buf.len().saturating_add(chunk.len()) > MAX_SSE_BODY_BYTES {
            return Err("Luồng phản hồi AI vượt quá giới hạn 32 MB.".to_string());
        }
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            let line_str = String::from_utf8_lossy(&line_bytes);
            let line = line_str.trim_end_matches(['\r', '\n']);
            if let Some(payload) = line.strip_prefix("data:") {
                let p = payload.trim();
                if p == "[DONE]" {
                    return Ok(true);
                }
                if !p.is_empty() && on_data(p)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn is_plain_json(&self) -> Option<String> {
        let s = String::from_utf8_lossy(&self.buf).trim().to_string();
        if s.starts_with('{') || s.starts_with('[') {
            Some(s)
        } else {
            None
        }
    }
}

fn append_preview_snippet(preview: &mut String, chunk: &[u8], max_chars: usize) {
    let current_chars = preview.chars().count();
    if current_chars >= max_chars {
        return;
    }
    let text = String::from_utf8_lossy(chunk);
    for ch in text.chars().take(max_chars - current_chars) {
        preview.push(ch);
    }
}

fn finalize_http_200_accum(
    accum: ParsedResponseAccum,
    total_bytes: usize,
    parsed_events: usize,
    raw_preview: &str,
    api_label: &str,
) -> Result<ParsedResponseAccum, String> {
    if accum.has_content() {
        return Ok(accum);
    }
    let trimmed_preview = raw_preview.trim();
    if total_bytes == 0 || trimmed_preview.is_empty() {
        return Err(format!(
            "Máy chủ {api_label} trả về HTTP 200 nhưng nội dung phản hồi rỗng."
        ));
    }
    let snippet: String = trimmed_preview.chars().take(180).collect();
    if parsed_events == 0 {
        let lower = trimmed_preview.to_ascii_lowercase();
        if lower.contains("<!doctype") || lower.contains("<html") {
            return Err(format!(
                "Máy chủ {api_label} trả về trang HTML thay vì dữ liệu AI (HTTP 200): {snippet}"
            ));
        }
        return Err(format!(
            "Phản hồi HTTP 200 từ {api_label} không phải luồng SSE hay JSON hợp lệ: {snippet}"
        ));
    }
    Err(format!(
        "Máy chủ {api_label} trả về HTTP 200 nhưng không có nội dung văn bản hay hình ảnh nào."
    ))
}

async fn call_responses_api(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    instructions: &str,
    input_items: Vec<Value>,
    tools: Vec<Value>,
    cancel: &AtomicBool,
    mut on_delta: impl FnMut(&str) + Send,
) -> Result<ParsedResponseAccum, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let url = format!("{base}/responses");
    let mut payload = json!({
        "model": cfg.model.trim(),
        "instructions": instructions,
        "input": input_items,
        "stream": true,
        "store": false,
    });
    if !tools.is_empty() {
        payload["tools"] = Value::Array(tools);
    }

    let req = apply_auth_headers(
        http.post(&url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&payload),
        cfg,
    )?;
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối OpenAI Responses API: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format_api_error(status, &body));
    }

    let is_json_resp = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if is_json_resp {
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Lỗi đọc phản hồi JSON từ OpenAI: {e}"))?;
        if body.trim().is_empty() {
            return Err("Máy chủ OpenAI Responses trả về HTTP 200 nhưng nội dung JSON rỗng.".to_string());
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi JSON từ OpenAI không hợp lệ: {e}"))?;
        let mut accum = ParsedResponseAccum::default();
        process_responses_json_event(&val, &mut accum, &mut on_delta)?;
        return finalize_http_200_accum(accum, body.len(), 1, &body, "OpenAI Responses");
    }

    let mut sse = SseParser::new();
    let mut accum = ParsedResponseAccum::default();
    let mut total_bytes: usize = 0;
    let mut parsed_events: usize = 0;
    let mut raw_preview = String::new();
    let mut saw_done = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối stream OpenAI gián đoạn: {e}"))?
    {
        if cancel.load(Ordering::Acquire) {
            return Err("Đã hủy yêu cầu AI.".to_string());
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        append_preview_snippet(&mut raw_preview, &chunk, 260);
        let done = sse.push_and_drain(&chunk, |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                parsed_events += 1;
                return process_responses_json_event(&val, &mut accum, &mut on_delta);
            }
            Ok(false)
        })?;
        if done {
            saw_done = true;
            break;
        }
    }
    if !saw_done && !accum.has_content() {
        if let Some(raw_json) = sse.is_plain_json() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                parsed_events += 1;
                process_responses_json_event(&val, &mut accum, &mut on_delta)?;
            }
        }
    }
    finalize_http_200_accum(
        accum,
        total_bytes,
        parsed_events,
        &raw_preview,
        "OpenAI Responses",
    )
}

async fn call_chat_completions_api(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    instructions: &str,
    messages: Vec<Value>,
    cancel: &AtomicBool,
    mut on_delta: impl FnMut(&str) + Send,
) -> Result<ParsedResponseAccum, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let url = format!("{base}/chat/completions");
    let mut full_msgs = vec![json!({
        "role": "system",
        "content": instructions,
    })];
    full_msgs.extend(messages);
    let payload = json!({
        "model": cfg.model.trim(),
        "messages": full_msgs,
        "stream": true,
    });

    let req = apply_auth_headers(
        http.post(&url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&payload),
        cfg,
    )?;
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối Chat Completions API: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format_api_error(status, &body));
    }

    let is_json_resp = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if is_json_resp {
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Lỗi đọc phản hồi JSON: {e}"))?;
        if body.trim().is_empty() {
            return Err("Máy chủ Chat Completions trả về HTTP 200 nhưng nội dung JSON rỗng.".to_string());
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi JSON không hợp lệ: {e}"))?;
        let mut accum = ParsedResponseAccum::default();
        process_chat_completions_json_event(&val, &mut accum, &mut on_delta)?;
        return finalize_http_200_accum(accum, body.len(), 1, &body, "Chat Completions");
    }

    let mut sse = SseParser::new();
    let mut accum = ParsedResponseAccum::default();
    let mut total_bytes: usize = 0;
    let mut parsed_events: usize = 0;
    let mut raw_preview = String::new();
    let mut saw_done = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối stream Chat Completions gián đoạn: {e}"))?
    {
        if cancel.load(Ordering::Acquire) {
            return Err("Đã hủy yêu cầu AI.".to_string());
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        append_preview_snippet(&mut raw_preview, &chunk, 260);
        let done = sse.push_and_drain(&chunk, |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                parsed_events += 1;
                process_chat_completions_json_event(&val, &mut accum, &mut on_delta)?;
            }
            Ok(false)
        })?;
        if done {
            saw_done = true;
            break;
        }
    }
    if !saw_done && !accum.has_content() {
        if let Some(raw_json) = sse.is_plain_json() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                parsed_events += 1;
                process_chat_completions_json_event(&val, &mut accum, &mut on_delta)?;
            }
        }
    }
    finalize_http_200_accum(
        accum,
        total_bytes,
        parsed_events,
        &raw_preview,
        "Chat Completions",
    )
}

async fn call_images_generations_api(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    prompt: &str,
) -> Result<Vec<u8>, (Option<reqwest::StatusCode>, String)> {
    let base = normalized_base_url(&cfg.base_url).map_err(|e| (None, e))?;
    let url = format!("{base}/images/generations");
    let img_model = if cfg.model.to_ascii_lowercase().contains("image")
        || cfg.model.to_ascii_lowercase().contains("dall-e")
        || cfg.model.to_ascii_lowercase().contains("flux")
    {
        cfg.model.trim().to_string()
    } else {
        "gpt-image-1".to_string()
    };

    let payload = json!({
        "model": img_model,
        "prompt": prompt,
        "size": "1024x1024",
    });
    let req = apply_auth_headers(http.post(&url).json(&payload), cfg).map_err(|e| (None, e))?;
    let resp = req
        .send()
        .await
        .map_err(|e| (None, format!("Không thể kết nối Images API: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err((Some(status), format_api_error(status, &body)));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| (None, format!("Lỗi đọc kết quả tạo ảnh: {e}")))?;
    if body.trim().is_empty() {
        return Err((
            Some(status),
            "Images API trả về HTTP 200 nhưng nội dung phản hồi rỗng.".to_string(),
        ));
    }
    let val: Value = serde_json::from_str(&body)
        .map_err(|e| (None, format!("Phản hồi Images API lỗi: {e}")))?;
    let first = val
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| (None, "Images API không trả về dữ liệu ảnh.".to_string()))?;

    if let Some(b64) = first.get("b64_json").and_then(|x| x.as_str()) {
        return B64
            .decode(b64.trim())
            .map_err(|e| (None, format!("Giải mã ảnh base64 thất bại: {e}")));
    }
    if let Some(img_url) = first.get("url").and_then(|x| x.as_str()) {
        let u = img_url.trim();
        if !url_guard::is_safe_http_url(u) {
            return Err((None, "URL ảnh trả về không hợp lệ.".to_string()));
        }
        let img_resp = http
            .get(u)
            .send()
            .await
            .map_err(|e| (None, format!("Không tải được ảnh AI vừa tạo: {e}")))?;
        if !img_resp.status().is_success() {
            return Err((
                Some(img_resp.status()),
                format!("Tải ảnh AI thất bại (HTTP {}).", img_resp.status()),
            ));
        }
        let bytes = img_resp
            .bytes()
            .await
            .map_err(|e| (None, format!("Lỗi đọc bytes ảnh AI: {e}")))?;
        if bytes.len() > MAX_GENERATED_IMAGE_BYTES {
            return Err((None, "Ảnh AI vượt quá giới hạn 24 MB.".to_string()));
        }
        return Ok(bytes.to_vec());
    }
    Err((
        None,
        "Images API không trả về `b64_json` hay `url`.".to_string(),
    ))
}

fn is_gemini_style_image_model(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    (lower.contains("gemini") && lower.contains("image")) || lower.contains("nano-banana")
}

fn extract_data_image_uri_b64(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let rest = trimmed.strip_prefix("data:image/")?;
    let (mime_sub, after_b64) = rest.split_once(";base64,")?;
    let mime_lower = mime_sub.trim().to_ascii_lowercase();
    if !matches!(mime_lower.as_str(), "png" | "jpeg" | "jpg" | "webp" | "gif") {
        return None;
    }
    let b64: String = after_b64
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | '"' | '\'' | '>'))
        .collect();
    if b64.is_empty() {
        None
    } else {
        Some(b64)
    }
}

fn extract_data_image_from_text(text: &str) -> Option<(String, String)> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("data:image/")?;
    let slice = &text[idx..];
    let b64 = extract_data_image_uri_b64(slice)?;
    let before = &text[..idx];
    let end_rel = slice
        .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>'))
        .unwrap_or(slice.len());
    let after = &slice[end_rel..];

    let cleaned = if let Some(md_start) = before.rfind("![") {
        let between = &before[md_start + 2..];
        if between.contains("](") && after.starts_with(')') {
            format!(
                "{}{}",
                before[..md_start].trim_end(),
                after[1..].trim_start()
            )
        } else {
            format!("{}{}", before.trim_end(), after.trim_start())
        }
    } else {
        format!("{}{}", before.trim_end(), after.trim_start())
    };
    Some((b64, cleaned.trim().to_string()))
}

fn extract_image_from_chat_completions_json(val: &Value) -> Option<(String, String)> {
    let msg = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|c| c.get("message"))?;

    let caption = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    if let Some(images) = msg.get("images").and_then(|x| x.as_array()) {
        for item in images {
            let url_opt = item
                .get("image_url")
                .and_then(|u| u.get("url"))
                .and_then(|s| s.as_str())
                .or_else(|| item.get("url").and_then(|s| s.as_str()))
                .or_else(|| item.as_str());
            if let Some(url) = url_opt {
                if let Some(b64) = extract_data_image_uri_b64(url) {
                    return Some((b64, caption));
                }
            }
        }
    }

    if let Some(content_str) = msg.get("content").and_then(|c| c.as_str()) {
        if let Some(res) = extract_data_image_from_text(content_str) {
            return Some(res);
        }
    }

    if let Some(parts) = msg.get("content").and_then(|c| c.as_array()) {
        let mut text_caption = String::new();
        let mut found_b64: Option<String> = None;
        for part in parts {
            let ptype = part.get("type").and_then(|x| x.as_str()).unwrap_or("");
            if ptype == "image_url" {
                if let Some(url) = part
                    .get("image_url")
                    .and_then(|u| u.get("url"))
                    .and_then(|s| s.as_str())
                {
                    if let Some(b64) = extract_data_image_uri_b64(url) {
                        found_b64 = Some(b64);
                    }
                }
            } else if let Some(t) = part.get("text").and_then(|x| x.as_str()) {
                if found_b64.is_none() {
                    if let Some((b64, cleaned)) = extract_data_image_from_text(t) {
                        found_b64 = Some(b64);
                        if !cleaned.is_empty() {
                            text_caption.push_str(&cleaned);
                        }
                        continue;
                    }
                }
                if !t.trim().is_empty() {
                    text_caption.push_str(t.trim());
                }
            }
        }
        if let Some(b64) = found_b64 {
            return Some((b64, text_caption.trim().to_string()));
        }
    }
    None
}

async fn call_chat_completions_image_fallback(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    prompt: &str,
    model_override: &str,
) -> Result<ParsedResponseAccum, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let url = format!("{base}/chat/completions");
    let img_model = if model_override.trim().is_empty() {
        "gemini-3.1-flash-image"
    } else {
        model_override.trim()
    };
    let payload = json!({
        "model": img_model,
        "messages": [
            {
                "role": "system",
                "content": "Generate the requested image and return it cleanly."
            },
            {
                "role": "user",
                "content": prompt
            }
        ],
        "stream": false,
    });
    let req = apply_auth_headers(http.post(&url).json(&payload), cfg)?;
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối Chat Completions fallback tạo ảnh: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format_api_error(status, &body));
    }
    if body.trim().is_empty() {
        return Err(
            "Chat Completions fallback trả về HTTP 200 nhưng nội dung phản hồi rỗng.".to_string(),
        );
    }

    let mut accum = ParsedResponseAccum::default();
    if let Ok(val) = serde_json::from_str::<Value>(&body) {
        if let Some(err_msg) = extract_embedded_json_error(&val) {
            return Err(err_msg);
        }
        if let Some((b64, caption)) = extract_image_from_chat_completions_json(&val) {
            let decoded = B64
                .decode(b64.trim())
                .map_err(|e| format!("Giải mã ảnh base64 thất bại: {e}"))?;
            if decoded.len() > MAX_GENERATED_IMAGE_BYTES {
                return Err("Ảnh AI vượt quá giới hạn 24 MB.".to_string());
            }
            accum.text = caption;
            accum.image_b64 = Some(b64);
            return Ok(accum);
        }
    } else {
        let mut sse = SseParser::new();
        let _ = sse.push_and_drain(body.as_bytes(), |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                process_chat_completions_json_event(&val, &mut accum, &mut |_| {})?;
            }
            Ok(false)
        })?;
        if let Some((b64, caption)) = extract_data_image_from_text(&accum.text) {
            let decoded = B64
                .decode(b64.trim())
                .map_err(|e| format!("Giải mã ảnh base64 thất bại: {e}"))?;
            if decoded.len() > MAX_GENERATED_IMAGE_BYTES {
                return Err("Ảnh AI vượt quá giới hạn 24 MB.".to_string());
            }
            accum.text = caption;
            accum.image_b64 = Some(b64);
            return Ok(accum);
        }
    }

    Err("Gateway không trả về dữ liệu ảnh trong phản hồi /chat/completions.".to_string())
}

async fn call_openai_image_generation_with_fallback(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    prompt: &str,
) -> Result<ParsedResponseAccum, String> {
    if is_gemini_style_image_model(&cfg.model) {
        return call_chat_completions_image_fallback(http, cfg, prompt, cfg.model.trim()).await;
    }
    match call_images_generations_api(http, cfg, prompt).await {
        Ok(bytes) => Ok(ParsedResponseAccum {
            text: String::new(),
            citations: Vec::new(),
            seen_urls: HashSet::new(),
            image_b64: Some(B64.encode(bytes)),
        }),
        Err((Some(status), err)) if matches!(status.as_u16(), 404 | 405 | 501) => {
            let fallback_model = if is_gemini_style_image_model(&cfg.model) {
                cfg.model.trim()
            } else {
                "gemini-3.1-flash-image"
            };
            call_chat_completions_image_fallback(http, cfg, prompt, fallback_model)
                .await
                .map_err(|fallback_err| format!("{err} (Fallback /chat/completions: {fallback_err})"))
        }
        Err((_, err)) => Err(err),
    }
}

#[derive(Debug, Clone)]
struct GeminiInlinePart {
    mime_type: String,
    data_b64: String,
}

fn parse_data_url_to_inline_part(data_url: &str) -> Option<GeminiInlinePart> {
    let rest = data_url.trim().strip_prefix("data:")?;
    let (meta, data_b64) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?.trim();
    let clean_b64 = data_b64.trim();
    if mime.is_empty() || clean_b64.is_empty() {
        return None;
    }
    let estimated_bytes = (clean_b64.len() / 4) * 3;
    if estimated_bytes > MAX_GEMINI_INLINE_BYTES {
        return None;
    }
    Some(GeminiInlinePart {
        mime_type: mime.to_string(),
        data_b64: clean_b64.to_string(),
    })
}

fn resolve_gemini_inline_part(
    doc: Option<&ExtractedDocument>,
    attachment_path: Option<&Path>,
) -> Result<Option<GeminiInlinePart>, String> {
    if let Some(d) = doc {
        if let Some(img_url) = &d.image_data_url {
            if let Some(part) = parse_data_url_to_inline_part(img_url) {
                return Ok(Some(part));
            }
            return Err("Hình ảnh vượt quá giới hạn 14 MB cho Gemini inlineData.".to_string());
        }
        if let Some(pdf_url) = &d.pdf_data_url {
            if let Some(part) = parse_data_url_to_inline_part(pdf_url) {
                return Ok(Some(part));
            }
            if d.text.trim().is_empty() {
                return Err("Tệp PDF vượt quá giới hạn 14 MB cho Gemini inlineData.".to_string());
            }
            return Ok(None);
        }
    }
    if let Some(path) = attachment_path {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.is_file() && meta.len() <= MAX_GEMINI_INLINE_BYTES as u64 {
                let is_pdf_ext = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.trim().eq_ignore_ascii_case("pdf"));
                if is_pdf_ext {
                    let bytes = std::fs::read(path)
                        .map_err(|e| format!("Không thể đọc tệp PDF đính kèm: {e}"))?;
                    if bytes.len() <= MAX_GEMINI_INLINE_BYTES && bytes.starts_with(b"%PDF-") {
                        return Ok(Some(GeminiInlinePart {
                            mime_type: "application/pdf".to_string(),
                            data_b64: B64.encode(&bytes),
                        }));
                    }
                }
            }
        }
    }
    Ok(None)
}

fn build_gemini_contents(
    history: &[HistoryTurnInput],
    user_prompt: &str,
    doc: Option<&ExtractedDocument>,
    extra_text: &str,
    inline_part: Option<&GeminiInlinePart>,
) -> Vec<Value> {
    let mut contents: Vec<Value> = history
        .iter()
        .filter(|h| !h.content.trim().is_empty())
        .map(|h| {
            let role = if h.role == "assistant" || h.role == "model" {
                "model"
            } else {
                "user"
            };
            json!({
                "role": role,
                "parts": [{ "text": h.content }],
            })
        })
        .collect();

    let mut combined = user_prompt.trim().to_string();
    if !extra_text.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str(extra_text.trim());
    }
    if let Some(d) = doc {
        if !d.text.trim().is_empty() {
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(&format!(
                "=== Nội dung tệp: {} ({}) ===\n{}",
                d.filename,
                d.format_label,
                d.text.trim()
            ));
        }
    }

    let mut user_parts = Vec::new();
    if !combined.is_empty() {
        user_parts.push(json!({ "text": combined }));
    }
    if let Some(part) = inline_part {
        user_parts.push(json!({
            "inlineData": {
                "mimeType": part.mime_type,
                "data": part.data_b64,
            }
        }));
    }
    if user_parts.is_empty() {
        user_parts.push(json!({ "text": "Xin chào!" }));
    }

    contents.push(json!({
        "role": "user",
        "parts": user_parts,
    }));
    contents
}

async fn call_gemini_generate_content_sse(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    instructions: &str,
    contents: Vec<Value>,
    tools: Vec<Value>,
    cancel: &AtomicBool,
    mut on_delta: impl FnMut(&str) + Send,
) -> Result<ParsedResponseAccum, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let model = clean_gemini_model_id(&cfg.model);
    if model.is_empty() {
        return Err("Chưa cấu hình tên model Gemini trong Cài đặt AI.".to_string());
    }
    let url = format!("{base}/models/{model}:streamGenerateContent?alt=sse");

    let mut payload = json!({
        "contents": contents,
    });
    if !instructions.trim().is_empty() {
        payload["systemInstruction"] = json!({
            "parts": [{ "text": instructions }]
        });
    }
    if !tools.is_empty() {
        payload["tools"] = Value::Array(tools);
    }

    let req = apply_auth_headers(
        http.post(&url)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(&payload),
        cfg,
    )?;
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối Google Gemini API: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format_api_error(status, &body));
    }

    let is_json_resp = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    if is_json_resp {
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Lỗi đọc phản hồi JSON từ Gemini: {e}"))?;
        if body.trim().is_empty() {
            return Err(
                "Máy chủ Google Gemini trả về HTTP 200 nhưng nội dung JSON rỗng.".to_string(),
            );
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi JSON từ Gemini không hợp lệ: {e}"))?;
        let mut accum = ParsedResponseAccum::default();
        process_gemini_json_event(&val, &mut accum, &mut on_delta)?;
        return finalize_http_200_accum(accum, body.len(), 1, &body, "Google Gemini");
    }

    let mut sse = SseParser::new();
    let mut accum = ParsedResponseAccum::default();
    let mut total_bytes: usize = 0;
    let mut parsed_events: usize = 0;
    let mut raw_preview = String::new();
    let mut saw_done = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối stream Gemini gián đoạn: {e}"))?
    {
        if cancel.load(Ordering::Acquire) {
            return Err("Đã hủy yêu cầu AI.".to_string());
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        append_preview_snippet(&mut raw_preview, &chunk, 260);
        let done = sse.push_and_drain(&chunk, |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                parsed_events += 1;
                process_gemini_json_event(&val, &mut accum, &mut on_delta)?;
            }
            Ok(false)
        })?;
        if done {
            saw_done = true;
            break;
        }
    }
    if !saw_done && !accum.has_content() {
        if let Some(raw_json) = sse.is_plain_json() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                parsed_events += 1;
                process_gemini_json_event(&val, &mut accum, &mut on_delta)?;
            }
        }
    }
    finalize_http_200_accum(
        accum,
        total_bytes,
        parsed_events,
        &raw_preview,
        "Google Gemini",
    )
}

fn resolve_gemini_image_model(raw_model: &str) -> String {
    let clean = clean_gemini_model_id(raw_model);
    let lower = clean.to_ascii_lowercase();
    if clean.is_empty() {
        return "gemini-2.5-flash-image".to_string();
    }
    if lower.contains("image") || lower.contains("imagen") || lower.contains("nano-banana") {
        clean.to_string()
    } else {
        "gemini-2.5-flash-image".to_string()
    }
}

async fn call_gemini_image_generation(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    prompt: &str,
) -> Result<ParsedResponseAccum, String> {
    let base = normalized_base_url(&cfg.base_url)?;
    let img_model = resolve_gemini_image_model(&cfg.model);
    let is_imagen = img_model.to_ascii_lowercase().starts_with("imagen-");

    if is_imagen {
        let url = format!("{base}/models/{img_model}:predict");
        let payload = json!({
            "instances": [{ "prompt": prompt }],
            "parameters": { "sampleCount": 1 },
        });
        let req = apply_auth_headers(http.post(&url).json(&payload), cfg)?;
        let resp = req
            .send()
            .await
            .map_err(|e| format!("Không thể kết nối Imagen API: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format_api_error(status, &body));
        }
        let body = resp
            .text()
            .await
            .map_err(|e| format!("Lỗi đọc kết quả tạo ảnh Imagen: {e}"))?;
        if body.trim().is_empty() {
            return Err("Imagen API trả về HTTP 200 nhưng nội dung phản hồi rỗng.".to_string());
        }
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi Imagen API không hợp lệ: {e}"))?;
        if let Some(err_msg) = extract_embedded_json_error(&val) {
            return Err(err_msg);
        }
        let first = val
            .get("predictions")
            .and_then(|p| p.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| {
                "Imagen API không trả về dữ liệu ảnh trong `predictions`.".to_string()
            })?;
        let b64 = first
            .get("bytesBase64Encoded")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Imagen API không trả về `bytesBase64Encoded`.".to_string())?;
        let decoded = B64
            .decode(b64)
            .map_err(|e| format!("Giải mã ảnh Imagen base64 thất bại: {e}"))?;
        if decoded.len() > MAX_GENERATED_IMAGE_BYTES {
            return Err("Ảnh AI vượt quá giới hạn 24 MB.".to_string());
        }
        return Ok(ParsedResponseAccum {
            text: String::new(),
            citations: Vec::new(),
            seen_urls: HashSet::new(),
            image_b64: Some(b64.to_string()),
        });
    }

    let url = format!("{base}/models/{img_model}:generateContent");
    let payload = json!({
        "contents": [{
            "role": "user",
            "parts": [{ "text": prompt }]
        }],
        "generationConfig": {
            "responseModalities": ["TEXT", "IMAGE"]
        }
    });
    let req = apply_auth_headers(http.post(&url).json(&payload), cfg)?;
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối Gemini Image API: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format_api_error(status, &body));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Lỗi đọc kết quả tạo ảnh Gemini: {e}"))?;
    if body.trim().is_empty() {
        return Err("Gemini Image API trả về HTTP 200 nhưng nội dung phản hồi rỗng.".to_string());
    }
    let val: Value = serde_json::from_str(&body)
        .map_err(|e| format!("Phản hồi Gemini Image API không hợp lệ: {e}"))?;
    let mut accum = ParsedResponseAccum::default();
    process_gemini_json_event(&val, &mut accum, &mut |_| {})?;
    let Some(b64) = accum.image_b64.as_deref() else {
        let detail = accum.text.trim();
        if !detail.is_empty() {
            let snippet: String = detail.chars().take(200).collect();
            return Err(format!("Gemini không trả về dữ liệu ảnh: {snippet}"));
        }
        return Err("Gemini Image API không trả về dữ liệu ảnh (`inlineData`).".to_string());
    };
    let decoded = B64
        .decode(b64.trim())
        .map_err(|e| format!("Giải mã ảnh Gemini base64 thất bại: {e}"))?;
    if decoded.len() > MAX_GENERATED_IMAGE_BYTES {
        return Err("Ảnh AI vượt quá giới hạn 24 MB.".to_string());
    }
    Ok(accum)
}

fn save_generated_image_bytes(output_dir: &Path, bytes: &[u8]) -> Result<PathBuf, String> {
    let dir = output_dir.join("ai_images");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Không tạo được thư mục ai_images: {e}"))?;
    let ext = if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else {
        "png"
    };
    let ts = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
    let path = dir.join(format!("lvz_ai_{ts}.{ext}"));
    std::fs::write(&path, bytes).map_err(|e| format!("Không thể lưu ảnh AI xuống đĩa: {e}"))?;
    Ok(path)
}

pub fn strip_markdown_code_fence(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .split_once('\n')
            .map(|(_, body)| body)
            .unwrap_or(rest);
        if let Some(stripped) = after_lang.trim_end().strip_suffix("```") {
            return stripped.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn build_user_content_parts_responses(
    prompt: &str,
    doc: Option<&ExtractedDocument>,
    extra_text: &str,
) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut combined = prompt.trim().to_string();
    if !extra_text.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str(extra_text.trim());
    }
    if let Some(d) = doc {
        if !d.text.trim().is_empty() {
            if !combined.is_empty() {
                combined.push_str("\n\n");
            }
            combined.push_str(&format!(
                "=== Nội dung tệp: {} ({}) ===\n{}",
                d.filename,
                d.format_label,
                d.text.trim()
            ));
        }
    }
    if !combined.is_empty() {
        parts.push(json!({ "type": "input_text", "text": combined }));
    }
    if let Some(d) = doc {
        if let Some(img_url) = &d.image_data_url {
            parts.push(json!({ "type": "input_image", "image_url": img_url }));
        }
        if let Some(pdf_url) = &d.pdf_data_url {
            parts.push(json!({
                "type": "input_file",
                "filename": d.filename,
                "file_data": pdf_url,
            }));
        }
    }
    parts
}

fn build_chat_completions_messages(
    history: &[HistoryTurnInput],
    user_prompt: &str,
    doc: Option<&ExtractedDocument>,
) -> Vec<Value> {
    let mut msgs: Vec<Value> = history
        .iter()
        .filter(|h| !h.content.trim().is_empty())
        .map(|h| {
            let role = if h.role == "assistant" {
                "assistant"
            } else {
                "user"
            };
            json!({ "role": role, "content": h.content })
        })
        .collect();

    let mut text = user_prompt.trim().to_string();
    if let Some(d) = doc {
        if !d.text.trim().is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&format!(
                "=== Nội dung tệp: {} ({}) ===\n{}",
                d.filename,
                d.format_label,
                d.text.trim()
            ));
        }
        if let Some(img_url) = &d.image_data_url {
            msgs.push(json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": text },
                    { "type": "image_url", "image_url": { "url": img_url } }
                ]
            }));
            return msgs;
        }
    }
    msgs.push(json!({ "role": "user", "content": text }));
    msgs
}

struct ModelCallRequest<'a> {
    instructions: &'a str,
    history: &'a [HistoryTurnInput],
    prompt: &'a str,
    doc: Option<&'a ExtractedDocument>,
    inline_part: Option<&'a GeminiInlinePart>,
    extra_text: &'a str,
    tools: Vec<Value>,
}

async fn run_model_call(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    req: ModelCallRequest<'_>,
    cancel: &AtomicBool,
    on_delta: &mut (dyn FnMut(&str) + Send),
) -> Result<ParsedResponseAccum, String> {
    let ModelCallRequest {
        instructions,
        history,
        prompt,
        doc,
        inline_part,
        extra_text,
        tools,
    } = req;
    let wire_mode = WireApiMode::from_config(&cfg.wire_api);
    match wire_mode {
        WireApiMode::Gemini => {
            let contents = build_gemini_contents(history, prompt, doc, extra_text, inline_part);
            call_gemini_generate_content_sse(
                http,
                cfg,
                instructions,
                contents,
                tools,
                cancel,
                on_delta,
            )
            .await
        }
        WireApiMode::Responses | WireApiMode::ChatCompletions => {
            let use_responses = wire_mode == WireApiMode::Responses
                || !tools.is_empty()
                || doc.is_some_and(|d| d.pdf_data_url.is_some());

            if use_responses {
                let mut input_items: Vec<Value> = history
                    .iter()
                    .filter(|h| !h.content.trim().is_empty())
                    .map(|h| {
                        let role = if h.role == "assistant" {
                            "assistant"
                        } else {
                            "user"
                        };
                        json!({
                            "role": role,
                            "content": [{ "type": "input_text", "text": h.content }],
                        })
                    })
                    .collect();
                let parts = build_user_content_parts_responses(prompt, doc, extra_text);
                input_items.push(json!({
                    "role": "user",
                    "content": parts,
                }));
                call_responses_api(http, cfg, instructions, input_items, tools, cancel, on_delta)
                    .await
            } else {
                let mut combined_prompt = prompt.trim().to_string();
                if !extra_text.trim().is_empty() {
                    if !combined_prompt.is_empty() {
                        combined_prompt.push_str("\n\n");
                    }
                    combined_prompt.push_str(extra_text.trim());
                }
                let msgs = build_chat_completions_messages(history, &combined_prompt, doc);
                call_chat_completions_api(http, cfg, instructions, msgs, cancel, on_delta).await
            }
        }
    }
}

fn emit_event(tx: &mpsc::UnboundedSender<Value>, val: Value) {
    let _ = tx.send(val);
}

#[allow(clippy::too_many_arguments)]
async fn execute_run_task(
    req_id: u64,
    mode: String,
    prompt: String,
    history: Vec<HistoryTurnInput>,
    attachment_path: Option<String>,
    target_lang: String,
    export_format: Option<String>,
    export_filename: Option<String>,
    conv_title: String,
    conv_messages: Vec<ZaloContextMsgInput>,
    cfg: AiRuntimeConfig,
    http: reqwest::Client,
    tx: mpsc::UnboundedSender<Value>,
    cancel: Arc<AtomicBool>,
) {
    let emit_status = |msg: &str| {
        emit_event(
            &tx,
            json!({ "type": "task_status", "req_id": req_id, "message": msg }),
        );
    };
    let mut emit_delta = |delta: &str| {
        emit_event(
            &tx,
            json!({ "type": "task_delta", "req_id": req_id, "delta": delta }),
        );
    };

    let output_dir = PathBuf::from(cfg.output_dir.trim());
    let wire_mode = WireApiMode::from_config(&cfg.wire_api);
    let target_lang_clean = if target_lang.trim().is_empty() {
        "Tiếng Việt".to_string()
    } else {
        target_lang.trim().to_string()
    };

    if mode == "generate_image" {
        if !cfg.image_generation {
            emit_event(
                &tx,
                json!({ "type": "task_error", "req_id": req_id, "error": "Tính năng tạo hình ảnh đang bị tắt trong Cài đặt AI." }),
            );
            return;
        }
        let mut final_img_bytes: Option<Vec<u8>> = None;
        let mut caption_text = String::new();

        match wire_mode {
            WireApiMode::Gemini => {
                emit_status("Đang gửi yêu cầu tạo hình ảnh tới Gemini...");
                match call_gemini_image_generation(&http, &cfg, prompt.trim()).await {
                    Ok(acc) => {
                        caption_text = acc.text;
                        if !caption_text.trim().is_empty() {
                            emit_delta(&caption_text);
                        }
                        if let Some(b64) = acc.image_b64 {
                            match B64.decode(b64.trim()) {
                                Ok(decoded) => final_img_bytes = Some(decoded),
                                Err(e) => {
                                    emit_event(
                                        &tx,
                                        json!({ "type": "task_error", "req_id": req_id, "error": format!("Giải mã ảnh Gemini base64 thất bại: {e}") }),
                                    );
                                    return;
                                }
                            }
                        }
                    }
                    Err(err) => {
                        emit_event(
                            &tx,
                            json!({ "type": "task_error", "req_id": req_id, "error": err }),
                        );
                        return;
                    }
                }
            }
            WireApiMode::Responses | WireApiMode::ChatCompletions => {
                emit_status("Đang gửi yêu cầu tạo hình ảnh tới OpenAI...");
                if wire_mode == WireApiMode::Responses {
                    let input_items = vec![json!({
                        "role": "user",
                        "content": [{
                            "type": "input_text",
                            "text": format!("Generate a high-quality image matching this description: {}", prompt.trim())
                        }]
                    })];
                    let tools = vec![json!({ "type": "image_generation", "size": "1024x1024" })];
                    match call_responses_api(
                        &http,
                        &cfg,
                        "Generate the requested image cleanly and provide a concise Vietnamese description.",
                        input_items,
                        tools,
                        &cancel,
                        &mut emit_delta,
                    )
                    .await
                    {
                        Ok(acc) => {
                            caption_text = acc.text;
                            if let Some(b64) = acc.image_b64 {
                                if let Ok(decoded) = B64.decode(b64.trim()) {
                                    final_img_bytes = Some(decoded);
                                }
                            }
                        }
                        Err(e) => {
                            // If server rejects Responses `image_generation` tool due to model/tool support, try /images/generations fallback unless forbidden.
                            if e.contains("client_not_allowed") || e.contains("coding CLI") || e.contains("401") {
                                emit_event(
                                    &tx,
                                    json!({ "type": "task_error", "req_id": req_id, "error": e }),
                                );
                                return;
                            }
                            emit_status("Đang chuyển sang /images/generations API...");
                        }
                    }
                }

                if final_img_bytes.is_none() {
                    match call_openai_image_generation_with_fallback(&http, &cfg, prompt.trim()).await {
                        Ok(acc) => {
                            if caption_text.trim().is_empty() && !acc.text.trim().is_empty() {
                                caption_text = acc.text;
                            }
                            if let Some(b64) = acc.image_b64 {
                                match B64.decode(b64.trim()) {
                                    Ok(bytes) => final_img_bytes = Some(bytes),
                                    Err(e) => {
                                        emit_event(
                                            &tx,
                                            json!({ "type": "task_error", "req_id": req_id, "error": format!("Giải mã ảnh base64 thất bại: {e}") }),
                                        );
                                        return;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            emit_event(
                                &tx,
                                json!({ "type": "task_error", "req_id": req_id, "error": err }),
                            );
                            return;
                        }
                    }
                }
            }
        }

        let Some(img_bytes) = final_img_bytes else {
            emit_event(
                &tx,
                json!({ "type": "task_error", "req_id": req_id, "error": "Không nhận được dữ liệu ảnh từ AI." }),
            );
            return;
        };
        match save_generated_image_bytes(&output_dir, &img_bytes) {
            Ok(img_path) => {
                let text = if caption_text.trim().is_empty() {
                    format!("Đã tạo xong hình ảnh theo mô tả: \"{}\"", prompt.trim())
                } else {
                    caption_text
                };
                emit_event(
                    &tx,
                    json!({
                        "type": "task_done",
                        "req_id": req_id,
                        "text": text,
                        "citations": [],
                        "image_path": img_path.to_string_lossy().to_string(),
                        "file_path": Value::Null,
                        "file_name": Value::Null,
                        "file_size": 0,
                    }),
                );
            }
            Err(e) => {
                emit_event(
                    &tx,
                    json!({ "type": "task_error", "req_id": req_id, "error": e }),
                );
            }
        }
        return;
    }

    // Optional attachment extraction (PDF, DOCX, XLSX, PPTX, TXT, CSV, Images...)
    let attach_path_opt = attachment_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let doc_opt = match attach_path_opt.as_deref() {
        Some(path) => {
            emit_status("Đang đọc và phân tích tệp đính kèm...");
            match extract_document(path) {
                Ok(d) => Some(d),
                Err(err) => {
                    emit_event(
                        &tx,
                        json!({ "type": "task_error", "req_id": req_id, "error": err }),
                    );
                    return;
                }
            }
        }
        None => None,
    };

    let gemini_inline_part = if wire_mode == WireApiMode::Gemini {
        match resolve_gemini_inline_part(doc_opt.as_ref(), attach_path_opt.as_deref()) {
            Ok(p) => p,
            Err(err) => {
                emit_event(
                    &tx,
                    json!({ "type": "task_error", "req_id": req_id, "error": err }),
                );
                return;
            }
        }
    } else {
        None
    };

    // Long document chunking for summarize_file / translate_file / read_file
    if let Some(doc) = &doc_opt {
        if doc.pdf_data_url.is_none()
            && doc.image_data_url.is_none()
            && doc.text.chars().count() > DOC_CHUNK_CHARS
            && matches!(mode.as_str(), "summarize_file" | "translate_file" | "read_file")
        {
            let chunks = chunk_text_preserving_paragraphs(&doc.text, DOC_CHUNK_CHARS);
            let total_chunks = chunks.len();
            let mut full_text = String::new();
            let mut all_citations = Vec::new();
            for (idx, chunk) in chunks.iter().enumerate() {
                if cancel.load(Ordering::Acquire) {
                    emit_event(
                        &tx,
                        json!({ "type": "task_error", "req_id": req_id, "error": "Đã hủy yêu cầu AI." }),
                    );
                    return;
                }
                emit_status(&format!(
                    "Đang xử lý phần {}/{} của tệp {}...",
                    idx + 1,
                    total_chunks,
                    doc.filename
                ));
                let instr = if mode == "translate_file" {
                    format!(
                        "Bạn là biên dịch viên chuyên nghiệp. Hãy dịch chính xác, tự nhiên toàn bộ đoạn văn bản sau sang {target_lang_clean}, giữ nguyên cấu trúc đề mục và số liệu."
                    )
                } else {
                    "Hãy tóm tắt đầy đủ ý chính, số liệu và điểm quan trọng của đoạn tài liệu sau bằng tiếng Việt rõ ràng.".to_string()
                };
                let user_req = format!(
                    "[Tệp: {} — Phần {}/{}]\n{}\n\n{}",
                    doc.filename,
                    idx + 1,
                    total_chunks,
                    prompt.trim(),
                    chunk
                );
                match run_model_call(
                    &http,
                    &cfg,
                    ModelCallRequest {
                        instructions: &instr,
                        history: &[],
                        prompt: &user_req,
                        doc: None,
                        inline_part: None,
                        extra_text: "",
                        tools: Vec::new(),
                    },
                    &cancel,
                    &mut emit_delta,
                )
                .await
                {
                    Ok(acc) => {
                        if !full_text.is_empty() {
                            full_text.push_str("\n\n");
                            emit_delta("\n\n");
                        }
                        full_text.push_str(acc.text.trim());
                        all_citations.extend(acc.citations);
                    }
                    Err(e) => {
                        emit_event(
                            &tx,
                            json!({ "type": "task_error", "req_id": req_id, "error": e }),
                        );
                        return;
                    }
                }
            }
            finish_with_optional_export(
                req_id,
                full_text,
                all_citations,
                export_format.as_deref(),
                export_filename.as_deref(),
                &output_dir,
                &tx,
            );
            return;
        }
    }

    // Format Zalo chat context if summarizing or translating conversation
    let conv_transcript = if !conv_messages.is_empty() {
        let mut s = format!("=== Hội thoại: {} ===\n", conv_title.trim());
        for m in &conv_messages {
            s.push_str(&format!("[{}] {}: {}\n", m.time, m.sender, m.content));
        }
        let (capped, _) = ai_doc::cap_chars_with_flag(&s, 80_000);
        capped
    } else {
        String::new()
    };

    let mut tools = Vec::new();
    let instructions = match mode.as_str() {
        "web_search" => {
            if wire_mode == WireApiMode::Gemini {
                tools.push(json!({ "google_search": {} }));
                emit_status("Đang tìm kiếm thông tin trực tuyến với Gemini...");
            } else {
                tools.push(json!({ "type": "web_search" }));
                emit_status("Đang tìm kiếm thông tin trực tuyến với OpenAI...");
            }
            "Bạn là trợ lý tìm kiếm và tổng hợp thông tin thời gian thực cho người dùng LVZ. Trả lời bằng tiếng Việt rõ ràng, chính xác, trích dẫn nguồn đáng tin cậy."
                .to_string()
        }
        "summarize_chat" => {
            emit_status("Đang đọc và tóm tắt cuộc trò chuyện...");
            "Bạn là trợ lý LVZ. Hãy đọc kỹ lịch sử hội thoại Zalo được cung cấp và viết bản tóm tắt có cấu trúc bằng tiếng Việt: (1) Chủ đề chính, (2) Các quyết định / thông tin quan trọng, (3) Việc cần làm tiếp theo."
                .to_string()
        }
        "translate_chat" => {
            emit_status(&format!("Đang dịch hội thoại sang {target_lang_clean}..."));
            format!(
                "Bạn là biên dịch viên chuyên nghiệp. Hãy dịch toàn bộ tin nhắn trong đoạn hội thoại Zalo sau sang {target_lang_clean}, giữ đúng tên người gửi, mốc thời gian và sắc thái tự nhiên."
            )
        }
        "translate_file" => {
            emit_status(&format!("Đang dịch tài liệu sang {target_lang_clean}..."));
            format!(
                "Bạn là biên dịch viên chuyên nghiệp. Hãy dịch chính xác toàn bộ nội dung tài liệu sang {target_lang_clean}, giữ rõ tiêu đề, bảng/danh sách và thuật ngữ."
            )
        }
        "summarize_file" | "read_file" => {
            emit_status("Đang phân tích và tóm tắt tài liệu...");
            "Bạn là trợ lý phân tích tài liệu LVZ. Đọc kỹ tài liệu đính kèm và trả lời bằng tiếng Việt có cấu trúc rõ ràng, giữ nguyên số liệu chính xác."
                .to_string()
        }
        "create_file" => {
            let fmt = export_format.as_deref().unwrap_or("docx");
            emit_status(&format!("Đang soạn nội dung và tạo tệp .{fmt}..."));
            match fmt.to_ascii_lowercase().as_str() {
                "csv" => "Hãy xuất ĐÚNG nội dung file CSV hợp lệ (chỉ gồm dòng tiêu đề và các dòng dữ liệu phân tách bằng dấu phẩy, KHÔNG giải thích thêm bên ngoài)."
                    .to_string(),
                "json" => "Hãy xuất ĐÚNG một JSON hợp lệ hoàn chỉnh theo yêu cầu, KHÔNG kèm chữ giải thích bên ngoài."
                    .to_string(),
                "html" => "Hãy xuất tài liệu Markdown hoặc HTML sạch, đầy đủ cấu trúc tiêu đề/đoạn/danh sách để lưu thành tệp."
                    .to_string(),
                _ => "Hãy soạn nội dung tài liệu hoàn chỉnh, chuyên nghiệp, cấu trúc Markdown rõ ràng (# Tiêu đề, ## Mục, - Danh sách) bằng tiếng Việt để lưu thẳng thành tệp cho người dùng."
                    .to_string(),
            }
        }
        _ => {
            if cfg.web_search && doc_opt.is_none() {
                match wire_mode {
                    WireApiMode::Gemini => tools.push(json!({ "google_search": {} })),
                    WireApiMode::Responses => tools.push(json!({ "type": "web_search" })),
                    WireApiMode::ChatCompletions => {}
                }
            }
            emit_status("Trợ lý AI đang suy nghĩ...");
            "Bạn là Trợ lý AI thông minh tích hợp trong LVZ (Zalo Native Client). Trả lời chính xác, súc tích, thân thiện bằng tiếng Việt (hoặc theo ngôn ngữ người dùng yêu cầu)."
                .to_string()
        }
    };

    let effective_prompt = if prompt.trim().is_empty() {
        match mode.as_str() {
            "summarize_file" | "read_file" => "Hãy đọc và tóm tắt chi tiết nội dung tệp này.".to_string(),
            "translate_file" => format!("Hãy dịch nội dung tệp này sang {target_lang_clean}."),
            "summarize_chat" => "Hãy tóm tắt đầy đủ nội dung cuộc trò chuyện này.".to_string(),
            "translate_chat" => format!("Hãy dịch cuộc trò chuyện này sang {target_lang_clean}."),
            _ => "Xin chào!".to_string(),
        }
    } else {
        prompt.trim().to_string()
    };

    match run_model_call(
        &http,
        &cfg,
        ModelCallRequest {
            instructions: &instructions,
            history: &history,
            prompt: &effective_prompt,
            doc: doc_opt.as_ref(),
            inline_part: gemini_inline_part.as_ref(),
            extra_text: &conv_transcript,
            tools,
        },
        &cancel,
        &mut emit_delta,
    )
    .await
    {
        Ok(accum) => {
            if mode == "create_file" {
                let fmt_str = export_format.as_deref().unwrap_or("docx");
                let cleaned = match ExportFormat::from_str_or_ext(fmt_str) {
                    ExportFormat::Csv | ExportFormat::Json | ExportFormat::Html => {
                        strip_markdown_code_fence(&accum.text)
                    }
                    _ => accum.text.clone(),
                };
                finish_with_optional_export(
                    req_id,
                    cleaned,
                    accum.citations,
                    Some(fmt_str),
                    export_filename.as_deref(),
                    &output_dir,
                    &tx,
                );
            } else {
                finish_with_optional_export(
                    req_id,
                    accum.text,
                    accum.citations,
                    export_format.as_deref(),
                    export_filename.as_deref(),
                    &output_dir,
                    &tx,
                );
            }
        }
        Err(err) => {
            emit_event(
                &tx,
                json!({ "type": "task_error", "req_id": req_id, "error": err }),
            );
        }
    }
}

fn finish_with_optional_export(
    req_id: u64,
    text: String,
    citations: Vec<AiCitationOut>,
    export_format: Option<&str>,
    export_filename: Option<&str>,
    output_dir: &Path,
    tx: &mpsc::UnboundedSender<Value>,
) {
    let mut file_path_val = Value::Null;
    let mut file_name_val = Value::Null;
    let mut file_size = 0u64;

    if let Some(fmt_raw) = export_format.map(str::trim).filter(|s| !s.is_empty()) {
        let fmt = ExportFormat::from_str_or_ext(fmt_raw);
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let default_name = format!("lvz_ai_{ts}.{}", fmt.ext());
        let target_name = export_filename
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_name);
        let files_dir = output_dir.join("ai_files");
        match write_exported_file(&files_dir, target_name, &text, fmt) {
            Ok(out_path) => {
                file_size = std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                let fname = out_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(target_name)
                    .to_string();
                file_path_val = Value::String(out_path.to_string_lossy().to_string());
                file_name_val = Value::String(fname);
            }
            Err(e) => {
                emit_event(
                    tx,
                    json!({ "type": "task_error", "req_id": req_id, "error": e }),
                );
                return;
            }
        }
    }

    emit_event(
        tx,
        json!({
            "type": "task_done",
            "req_id": req_id,
            "text": text,
            "citations": citations,
            "image_path": Value::Null,
            "file_path": file_path_val,
            "file_name": file_name_val,
            "file_size": file_size,
        }),
    );
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let stdout_handle = std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        while let Some(val) = out_rx.blocking_recv() {
            let line = format!("{val}\n");
            if stdout.write_all(line.as_bytes()).is_err() {
                break;
            }
            let _ = stdout.flush();
        }
    });

    emit_event(
        &out_tx,
        json!({ "type": "ready", "version": LVZ_AI_VERSION }),
    );

    let cfg_state = Arc::new(RwLock::new(AiRuntimeConfig::default()));
    let http_api = build_http_client(30);
    let http_run = build_http_client(300);
    let mut active_tasks: HashMap<u64, Arc<AtomicBool>> = HashMap::new();

    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin().lock();
        for line_res in stdin.lines() {
            match line_res {
                Ok(line) => {
                    if in_tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    while let Some(line) = in_rx.recv().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd: RpcCommand = match serde_json::from_str(trimmed) {
            Ok(c) => c,
            Err(e) => {
                emit_event(
                    &out_tx,
                    json!({ "type": "log", "message": format!("[LVZ-AI] Invalid RPC JSON: {e}") }),
                );
                continue;
            }
        };

        match cmd {
            RpcCommand::Configure { config } => {
                if let Ok(mut g) = cfg_state.write() {
                    *g = config;
                }
                emit_event(
                    &out_tx,
                    json!({ "type": "configured", "version": LVZ_AI_VERSION }),
                );
            }
            RpcCommand::ListModels { req_id } => {
                let cfg = cfg_state.read().map(|g| g.clone()).unwrap_or_default();
                let http = http_api.clone();
                let tx = out_tx.clone();
                tokio::spawn(async move {
                    match fetch_models_catalog(&http, &cfg).await {
                        Ok(models) => {
                            emit_event(
                                &tx,
                                json!({ "type": "models", "req_id": req_id, "models": models }),
                            );
                        }
                        Err(err) => {
                            emit_event(
                                &tx,
                                json!({ "type": "models_error", "req_id": req_id, "error": err }),
                            );
                        }
                    }
                });
            }
            RpcCommand::RunTask {
                req_id,
                mode,
                prompt,
                history,
                attachment_path,
                target_lang,
                export_format,
                export_filename,
                conv_title,
                conv_messages,
            } => {
                active_tasks.retain(|_, flag| !flag.load(Ordering::Acquire));
                let cancel = Arc::new(AtomicBool::new(false));
                active_tasks.insert(req_id, Arc::clone(&cancel));
                let cfg = cfg_state.read().map(|g| g.clone()).unwrap_or_default();
                let http = http_run.clone();
                let tx = out_tx.clone();
                tokio::spawn(execute_run_task(
                    req_id,
                    mode,
                    prompt,
                    history,
                    attachment_path,
                    target_lang,
                    export_format,
                    export_filename,
                    conv_title,
                    conv_messages,
                    cfg,
                    http,
                    tx,
                    cancel,
                ));
            }
            RpcCommand::CancelTask { req_id } => {
                if let Some(flag) = active_tasks.get(&req_id) {
                    flag.store(true, Ordering::Release);
                }
            }
            RpcCommand::Shutdown => {
                for (_, flag) in active_tasks.drain() {
                    flag.store(true, Ordering::Release);
                }
                break;
            }
        }
    }

    drop(out_tx);
    let _ = stdout_handle.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_responses_sse_handles_deltas_annotations_and_image_call() {
        let sse_chunks = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Xin \"}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"chào!\"}\n\n",
            "data: {\"type\":\"response.output_text.annotation.added\",\"annotation\":{\"url\":\"https://example.com/news\",\"title\":\"Nguồn tin\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"image_generation_call\",\"result\":\"QUFB\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
            "data: [DONE]\n\n"
        );
        let mut parser = SseParser::new();
        let mut accum = ParsedResponseAccum::default();
        let mut streamed = String::new();
        let done = parser
            .push_and_drain(sse_chunks.as_bytes(), |d| {
                let v: Value = serde_json::from_str(d).unwrap();
                process_responses_json_event(&v, &mut accum, &mut |s| streamed.push_str(s))
            })
            .unwrap();
        assert!(done);
        assert_eq!(streamed, "Xin chào!");
        assert_eq!(accum.text, "Xin chào!");
        assert_eq!(
            accum.citations,
            vec![AiCitationOut {
                title: "Nguồn tin".to_string(),
                url: "https://example.com/news".to_string(),
            }]
        );
        assert_eq!(accum.image_b64.as_deref(), Some("QUFB"));
    }

    fn assert_clean_coding_client_guidance(msg: &str) {
        assert!(msg.contains("coding CLI"));
        assert!(msg.contains("Codex"));
        assert!(msg.contains("Claude Code"));
        assert!(msg.contains("Cursor"));
        assert!(msg.contains("không giả mạo"));
        assert!(msg.contains("Cài đặt AI"));
        assert!(msg.contains("https://api.openai.com/v1"));
        assert!(msg.contains("https://openrouter.ai/api/v1"));
        assert!(msg.contains("Gemini"));
        assert!(msg.contains("Ollama"));
        assert!(
            !msg.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)),
            "Expected no raw Chinese characters in formatted error, got: {msg}"
        );
    }

    #[test]
    fn format_api_error_surfaces_client_not_allowed_clearly() {
        let body = r#"{"error":{"code":"client_not_allowed","message":"Only coding clients supported","type":"permission_error"}}"#;
        let msg = format_api_error(reqwest::StatusCode::FORBIDDEN, body);
        assert!(msg.contains("403 client_not_allowed"));
        assert_clean_coding_client_guidance(&msg);
    }

    #[test]
    fn format_api_error_handles_chinese_coding_client_json_variants_without_noise() {
        let with_code = r#"{"error":{"code":"client_not_allowed","message":"仅支持编程客户端（Codex / Claude Code）"}}"#;
        let msg_with_code = format_api_error(reqwest::StatusCode::FORBIDDEN, with_code);
        assert!(msg_with_code.contains("403 client_not_allowed"));
        assert!(!msg_with_code.contains("仅支持编程客户端"));
        assert_clean_coding_client_guidance(&msg_with_code);

        let without_code = r#"{"error":{"message":"仅支持编程客户端","type":"permission_error"}}"#;
        let msg_without_code = format_api_error(reqwest::StatusCode::FORBIDDEN, without_code);
        assert!(msg_without_code.contains("HTTP 403"));
        assert!(!msg_without_code.contains("仅支持编程客户端"));
        assert_clean_coding_client_guidance(&msg_without_code);

        let escaped_json = r#"{"error":{"message":"\u4ec5\u652f\u6301\u7f16\u7a0b\u5ba2\u6237\u7aef"}}"#;
        let msg_escaped = format_api_error(reqwest::StatusCode::FORBIDDEN, escaped_json);
        assert!(msg_escaped.contains("HTTP 403"));
        assert_clean_coding_client_guidance(&msg_escaped);
    }

    #[test]
    fn format_api_error_handles_raw_non_json_coding_client_messages() {
        let raw_cn = "仅支持编程客户端，请使用 Codex 或 Claude Code";
        let msg_cn = format_api_error(reqwest::StatusCode::FORBIDDEN, raw_cn);
        assert!(msg_cn.contains("HTTP 403"));
        assert_clean_coding_client_guidance(&msg_cn);

        let raw_en = "403 Forbidden: Only coding clients supported";
        let msg_en = format_api_error(reqwest::StatusCode::FORBIDDEN, raw_en);
        assert!(msg_en.contains("HTTP 403"));
        assert_clean_coding_client_guidance(&msg_en);

        let raw_code = "Gateway rejected request: client_not_allowed";
        let msg_code = format_api_error(reqwest::StatusCode::FORBIDDEN, raw_code);
        assert!(msg_code.contains("403 client_not_allowed"));
        assert_clean_coding_client_guidance(&msg_code);
    }

    #[test]
    fn format_api_error_keeps_standard_http_errors_intact() {
        let auth_body = r#"{"error":{"code":"invalid_api_key","message":"Incorrect API key provided"}}"#;
        let auth_msg = format_api_error(reqwest::StatusCode::UNAUTHORIZED, auth_body);
        assert!(auth_msg.contains("HTTP 401"));
        assert!(auth_msg.contains("Incorrect API key provided"));
        assert!(!auth_msg.contains("coding CLI"));

        let rate_body = r#"{"error":{"code":"rate_limit_exceeded","message":"Too many requests"}}"#;
        let rate_msg = format_api_error(reqwest::StatusCode::TOO_MANY_REQUESTS, rate_body);
        assert!(rate_msg.contains("HTTP 429"));
        assert!(rate_msg.contains("Too many requests"));
    }

    #[test]
    fn embedded_sse_and_chat_errors_translate_coding_client_restriction() {
        let sse_err: Value = serde_json::from_str(
            r#"{"type":"error","error":{"code":"client_not_allowed","message":"仅支持编程客户端"}}"#,
        )
        .unwrap();
        let mut accum = ParsedResponseAccum::default();
        let err = process_responses_json_event(&sse_err, &mut accum, &mut |_| {}).unwrap_err();
        assert!(err.contains("client_not_allowed"));
        assert_clean_coding_client_guidance(&err);

        let chat_err: Value = serde_json::from_str(
            r#"{"error":{"message":"仅支持编程客户端"}}"#,
        )
        .unwrap();
        let err_chat =
            process_chat_completions_json_event(&chat_err, &mut accum, &mut |_| {}).unwrap_err();
        assert_clean_coding_client_guidance(&err_chat);
    }

    #[test]
    fn parse_models_catalog_sorts_and_dedups() {
        let json_body = r#"{
          "object": "list",
          "data": [
            {"id": "gpt-6.1-sol", "display_name": "GPT-6.1 Sol", "owned_by": "openai"},
            {"id": "gpt-4.1", "owned_by": "openai"},
            {"id": "gpt-4.1", "owned_by": "openai"}
          ]
        }"#;
        let models = parse_models_catalog(json_body).expect("parse models");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "gpt-4.1");
        assert_eq!(models[1]["id"], "gpt-6.1-sol");
    }

    #[test]
    fn format_api_error_handles_empty_bodies_without_dangling_colon() {
        let cases = [
            (reqwest::StatusCode::BAD_GATEWAY, "", "502"),
            (reqwest::StatusCode::SERVICE_UNAVAILABLE, "   \r\n\t ", "503"),
            (reqwest::StatusCode::GATEWAY_TIMEOUT, "", "504"),
            (reqwest::StatusCode::NOT_FOUND, "", "404"),
            (reqwest::StatusCode::FORBIDDEN, "   ", "403"),
            (reqwest::StatusCode::UNAUTHORIZED, "", "401"),
            (reqwest::StatusCode::TOO_MANY_REQUESTS, "\n", "429"),
        ];
        for (status, body, expected_code) in cases {
            let msg = format_api_error(status, body);
            assert!(
                msg.contains(expected_code),
                "Expected status {expected_code} in message, got: {msg}"
            );
            assert!(
                !msg.trim_end().ends_with(':') && !msg.contains(": "),
                "Expected no dangling colon in empty-body error for {expected_code}, got: {msg}"
            );
        }
    }

    fn build_test_http_client() -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test reqwest client")
    }

    async fn spawn_mock_http_server(raw_response: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let _ = socket.write_all(raw_response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        format!("http://127.0.0.1:{}/v1", addr.port())
    }

    fn test_runtime_config(base_url: String) -> AiRuntimeConfig {
        AiRuntimeConfig {
            base_url,
            api_key: "test-key".to_string(),
            model: "gemini-4-hydrogen-medium".to_string(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn http_200_empty_and_non_sse_bodies_return_errors() {
        let http = build_test_http_client();
        let cancel = AtomicBool::new(false);

        let responses_cases = [
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "rỗng",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html><body>502 Bad Gateway</body></html>",
                "HTML",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nupstream gateway error without sse",
                "không phải luồng SSE hay JSON hợp lệ",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: [DONE]\n\n",
                "không phải luồng SSE hay JSON hợp lệ",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                "không có nội dung",
            ),
        ];

        for (raw, expected_substr) in responses_cases {
            let base = spawn_mock_http_server(raw).await;
            let cfg = test_runtime_config(base);
            let err = call_responses_api(
                &http,
                &cfg,
                "sys",
                vec![json!({"role": "user", "content": [{"type": "input_text", "text": "hi"}]})],
                Vec::new(),
                &cancel,
                |_| {},
            )
            .await
            .err()
            .expect("responses API should reject empty/non-SSE HTTP 200");
            assert!(
                err.contains("HTTP 200") && err.contains(expected_substr),
                "Unexpected responses HTTP 200 error (expected '{expected_substr}'): {err}"
            );
        }

        let chat_cases = [
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "rỗng",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<!DOCTYPE html><html><body>Gateway</body></html>",
                "HTML",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: [DONE]\n\n",
                "không phải luồng SSE hay JSON hợp lệ",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                "không có nội dung",
            ),
        ];

        for (raw, expected_substr) in chat_cases {
            let base = spawn_mock_http_server(raw).await;
            let cfg = test_runtime_config(base);
            let err = call_chat_completions_api(
                &http,
                &cfg,
                "sys",
                vec![json!({"role": "user", "content": "hi"})],
                &cancel,
                |_| {},
            )
            .await
            .err()
            .expect("chat completions API should reject empty/non-SSE HTTP 200");
            assert!(
                err.contains("HTTP 200") && err.contains(expected_substr),
                "Unexpected chat HTTP 200 error (expected '{expected_substr}'): {err}"
            );
        }
    }

    #[tokio::test]
    async fn http_200_valid_image_only_responses_are_preserved() {
        let http = build_test_http_client();
        let cancel = AtomicBool::new(false);
        let raw_sse = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"image_generation_call\",\"result\":\"QUFB\"}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
            "data: [DONE]\n\n"
        );
        let base = spawn_mock_http_server(raw_sse).await;
        let cfg = test_runtime_config(base);
        let acc = call_responses_api(
            &http,
            &cfg,
            "sys",
            vec![json!({"role": "user", "content": [{"type": "input_text", "text": "draw"}]})],
            Vec::new(),
            &cancel,
            |_| {},
        )
        .await
        .expect("image-only response should succeed");
        assert_eq!(acc.image_b64.as_deref(), Some("QUFB"));
        assert!(acc.text.is_empty());
    }

    async fn spawn_mock_http_server_capturing(
        raw_response: String,
    ) -> (String, tokio::sync::oneshot::Receiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind capturing mock server");
        let addr = listener.local_addr().expect("mock addr");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                while let Ok(n) = socket.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            let h_end = pos + 4;
                            header_end = Some(h_end);
                            let headers_str = String::from_utf8_lossy(&data[..pos]);
                            for line in headers_str.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let Some(h_end) = header_end {
                        let expected_total = h_end + content_len.unwrap_or(0);
                        if data.len() >= expected_total {
                            break;
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&data).into_owned());
                let _ = socket.write_all(raw_response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}/v1beta", addr.port()), rx)
    }

    fn gemini_test_config(base_url: String, api_key: &str, model: &str) -> AiRuntimeConfig {
        AiRuntimeConfig {
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            wire_api: "gemini".to_string(),
            custom_headers: vec![("x-custom-test".to_string(), "lvz-ok".to_string())],
            web_search: true,
            image_generation: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn gemini_list_models_parses_filters_sorts_and_uses_safe_auth_headers() {
        let http = build_test_http_client();
        let body = r#"{
          "models": [
            {
              "name": "models/text-embedding-004",
              "displayName": "Text Embedding 004",
              "supportedGenerationMethods": ["embedContent"]
            },
            {
              "name": "models/imagen-3.0-generate-002",
              "displayName": "Imagen 3.0",
              "supportedGenerationMethods": ["predict"]
            },
            {
              "name": "models/gemini-2.5-flash",
              "displayName": "Gemini 2.5 Flash",
              "supportedGenerationMethods": ["generateContent", "countTokens"]
            },
            {
              "name": "models/gemini-3-pro-preview",
              "displayName": "Gemini 3 Pro Preview",
              "supportedGenerationMethods": ["generateContent"]
            }
          ]
        }"#;
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let (base, req_rx) = spawn_mock_http_server_capturing(raw_resp.clone()).await;
        let cfg = gemini_test_config(base, "AIzaSyTestKey123", "gemini-2.5-flash");
        let models = fetch_models_catalog(&http, &cfg)
            .await
            .expect("gemini list models");
        let raw_req = req_rx.await.expect("captured request");
        let req_lower = raw_req.to_ascii_lowercase();
        assert!(raw_req.starts_with("GET /v1beta/models HTTP/1.1"));
        assert!(!raw_req.contains("?key="), "Must never leak key in URL");
        assert!(req_lower.contains("x-goog-api-key: aizasyteskey123") || raw_req.contains("AIzaSyTestKey123"));
        assert!(!req_lower.contains("authorization: bearer"));
        assert!(req_lower.contains("x-custom-test: lvz-ok"));

        let ids: Vec<&str> = models
            .iter()
            .filter_map(|m| m.get("id").and_then(|x| x.as_str()))
            .collect();
        assert_eq!(
            ids,
            vec![
                "gemini-3-pro-preview",
                "gemini-2.5-flash",
                "imagen-3.0-generate-002"
            ]
        );
        assert_eq!(models[1]["display_name"], "Gemini 2.5 Flash");

        // OAuth ya29.* token must use Authorization: Bearer instead of x-goog-api-key
        let (base_oauth, oauth_rx) = spawn_mock_http_server_capturing(raw_resp).await;
        let cfg_oauth = gemini_test_config(base_oauth, "ya29.test-oauth-token", "gemini-2.5-flash");
        let _ = fetch_models_catalog(&http, &cfg_oauth)
            .await
            .expect("gemini list models oauth");
        let raw_oauth_req = oauth_rx.await.expect("captured oauth request");
        let oauth_lower = raw_oauth_req.to_ascii_lowercase();
        assert!(raw_oauth_req.contains("Bearer ya29.test-oauth-token"));
        assert!(!oauth_lower.contains("x-goog-api-key:"));
    }

    #[tokio::test]
    async fn gemini_sse_chat_streams_deltas_and_google_search_grounding_citations() {
        let http = build_test_http_client();
        let cancel = AtomicBool::new(false);
        let sse_body = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"internal reasoning\"},{\"text\":\"Hà Nội \"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"hôm nay nắng nhẹ.\"}]},\"groundingMetadata\":{\"groundingChunks\":[{\"web\":{\"uri\":\"https://example.com/weather\",\"title\":\"Dự báo thời tiết\"}},{\"web\":{\"uri\":\"javascript:alert(1)\",\"title\":\"Unsafe\"}}]}}]}\n\n"
        );
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}",
            sse_body
        );
        let (base, req_rx) = spawn_mock_http_server_capturing(raw_resp).await;
        let cfg = gemini_test_config(base, "AIzaSySearchKey", "models/gemini-2.5-flash");
        let history = vec![
            HistoryTurnInput {
                role: "user".to_string(),
                content: "Chào bạn".to_string(),
            },
            HistoryTurnInput {
                role: "assistant".to_string(),
                content: "Xin chào!".to_string(),
            },
        ];
        let mut streamed = String::new();
        let acc = run_model_call(
            &http,
            &cfg,
            ModelCallRequest {
                instructions: "Trả lời ngắn gọn.",
                history: &history,
                prompt: "Thời tiết Hà Nội hôm nay?",
                doc: None,
                inline_part: None,
                extra_text: "",
                tools: vec![json!({ "google_search": {} })],
            },
            &cancel,
            &mut |d| streamed.push_str(d),
        )
        .await
        .expect("gemini sse chat succeeds");

        assert_eq!(streamed, "Hà Nội hôm nay nắng nhẹ.");
        assert_eq!(acc.text, "Hà Nội hôm nay nắng nhẹ.");
        assert_eq!(
            acc.citations,
            vec![AiCitationOut {
                title: "Dự báo thời tiết".to_string(),
                url: "https://example.com/weather".to_string(),
            }]
        );

        let raw_req = req_rx.await.expect("captured sse req");
        assert!(raw_req.starts_with(
            "POST /v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse HTTP/1.1"
        ));
        assert!(!raw_req.contains("?key="));
        let (_, body_str) = raw_req.split_once("\r\n\r\n").expect("http body");
        let body_json: Value = serde_json::from_str(body_str).expect("valid request json");
        assert_eq!(
            body_json["systemInstruction"]["parts"][0]["text"],
            "Trả lời ngắn gọn."
        );
        assert_eq!(body_json["contents"][0]["role"], "user");
        assert_eq!(body_json["contents"][1]["role"], "model");
        assert_eq!(body_json["contents"][2]["role"], "user");
        assert_eq!(body_json["tools"], json!([{ "google_search": {} }]));
    }

    #[tokio::test]
    async fn gemini_attachment_inline_data_supports_images_and_pdfs_within_14mb() {
        let http = build_test_http_client();
        let cancel = AtomicBool::new(false);

        let dir = std::env::temp_dir().join(format!("lvz_gemini_attach_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let pdf_path = dir.join("sample.pdf");
        let pdf_bytes = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n";
        std::fs::write(&pdf_path, pdf_bytes).expect("write temp pdf");

        let doc = extract_document(&pdf_path).expect("extract pdf");
        let inline = resolve_gemini_inline_part(Some(&doc), Some(&pdf_path))
            .expect("resolve inline part")
            .expect("pdf <= 14MB must produce inlineData");
        assert_eq!(inline.mime_type, "application/pdf");
        assert_eq!(inline.data_b64, B64.encode(pdf_bytes));

        // Oversized > 14MB PDF data URL must be bounded safely
        let oversized_b64 = "A".repeat((MAX_GEMINI_INLINE_BYTES / 3 + 32) * 4);
        let oversized_doc = ExtractedDocument {
            filename: "huge.pdf".to_string(),
            format_label: "Tài liệu PDF".to_string(),
            text: String::new(),
            image_data_url: None,
            pdf_data_url: Some(format!("data:application/pdf;base64,{oversized_b64}")),
            truncated: false,
            note: String::new(),
        };
        let err = resolve_gemini_inline_part(Some(&oversized_doc), None).unwrap_err();
        assert!(err.contains("14 MB"));

        // Verify inlineData + image data URL payload sent over wire
        let img_doc = ExtractedDocument {
            filename: "chart.png".to_string(),
            format_label: "Hình ảnh (image/png)".to_string(),
            text: String::new(),
            image_data_url: Some("data:image/png;base64,iVBORw0KGgo=".to_string()),
            pdf_data_url: None,
            truncated: false,
            note: String::new(),
        };
        let img_inline = resolve_gemini_inline_part(Some(&img_doc), None)
            .expect("resolve image inline")
            .expect("image inline present");

        let sse_resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Biểu đồ tăng trưởng.\"}]}}]}\n\n";
        let (base, req_rx) = spawn_mock_http_server_capturing(sse_resp.to_string()).await;
        let cfg = gemini_test_config(base, "AIzaSyAttach", "gemini-2.5-flash");
        let acc = run_model_call(
            &http,
            &cfg,
            ModelCallRequest {
                instructions: "Phân tích ảnh.",
                history: &[],
                prompt: "Mô tả biểu đồ này",
                doc: Some(&img_doc),
                inline_part: Some(&img_inline),
                extra_text: "",
                tools: Vec::new(),
            },
            &cancel,
            &mut |_| {},
        )
        .await
        .expect("gemini image attachment call");
        assert_eq!(acc.text, "Biểu đồ tăng trưởng.");

        let raw_req = req_rx.await.expect("captured attach req");
        let (_, body_str) = raw_req.split_once("\r\n\r\n").expect("http body");
        let body_json: Value = serde_json::from_str(body_str).expect("valid attach json");
        let parts = body_json["contents"][0]["parts"].as_array().expect("parts array");
        assert_eq!(parts[0]["text"], "Mô tả biểu đồ này");
        assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
        assert_eq!(parts[1]["inlineData"]["data"], "iVBORw0KGgo=");
    }

    #[tokio::test]
    async fn gemini_image_generation_supports_generate_content_and_imagen_predict() {
        let http = build_test_http_client();

        // 1. Text-only chat model defaults to gemini-2.5-flash-image and uses :generateContent
        let gc_body = r#"{
          "candidates": [{
            "content": {
              "parts": [
                {"text": "Ảnh chú mèo máy"},
                {"inlineData": {"mimeType": "image/png", "data": "QUFB"}}
              ]
            }
          }]
        }"#;
        let gc_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            gc_body.len(),
            gc_body
        );
        let (base_gc, req_gc_rx) = spawn_mock_http_server_capturing(gc_resp).await;
        let cfg_gc = gemini_test_config(base_gc, "AIzaSyImg", "gemini-2.5-flash");
        let acc_gc = call_gemini_image_generation(&http, &cfg_gc, "draw a cyber cat")
            .await
            .expect("gemini generateContent image");
        assert_eq!(acc_gc.text, "Ảnh chú mèo máy");
        assert_eq!(acc_gc.image_b64.as_deref(), Some("QUFB"));
        let raw_gc_req = req_gc_rx.await.expect("captured gc req");
        assert!(raw_gc_req
            .starts_with("POST /v1beta/models/gemini-2.5-flash-image:generateContent HTTP/1.1"));
        let (_, gc_req_body) = raw_gc_req.split_once("\r\n\r\n").expect("gc body");
        let gc_req_json: Value = serde_json::from_str(gc_req_body).expect("gc req json");
        assert_eq!(
            gc_req_json["generationConfig"]["responseModalities"],
            json!(["TEXT", "IMAGE"])
        );

        // 2. imagen-* model calls :predict and reads predictions[0].bytesBase64Encoded
        let predict_body = r#"{
          "predictions": [{
            "bytesBase64Encoded": "QkJC",
            "mimeType": "image/png"
          }]
        }"#;
        let predict_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            predict_body.len(),
            predict_body
        );
        let (base_im, req_im_rx) = spawn_mock_http_server_capturing(predict_resp).await;
        let cfg_im = gemini_test_config(base_im, "AIzaSyImagen", "imagen-3.0-generate-002");
        let acc_im = call_gemini_image_generation(&http, &cfg_im, "a sunlit mountain")
            .await
            .expect("imagen predict");
        assert_eq!(acc_im.image_b64.as_deref(), Some("QkJC"));
        let raw_im_req = req_im_rx.await.expect("captured imagen req");
        assert!(raw_im_req
            .starts_with("POST /v1beta/models/imagen-3.0-generate-002:predict HTTP/1.1"));
        let (_, im_req_body) = raw_im_req.split_once("\r\n\r\n").expect("im body");
        let im_req_json: Value = serde_json::from_str(im_req_body).expect("im req json");
        assert_eq!(im_req_json["instances"][0]["prompt"], "a sunlit mountain");
        assert_eq!(im_req_json["parameters"]["sampleCount"], 1);
    }

    #[tokio::test]
    async fn gemini_no_spoofing_and_error_envelopes_are_handled_cleanly() {
        let ua_lower = LVZ_AI_USER_AGENT.to_ascii_lowercase();
        assert!(!ua_lower.contains("codex"));
        assert!(!ua_lower.contains("claude"));
        assert!(!ua_lower.contains("cursor"));

        let google_err_json =
            r#"{"error":{"code":403,"message":"API key expired","status":"PERMISSION_DENIED"}}"#;
        let msg = format_api_error(reqwest::StatusCode::FORBIDDEN, google_err_json);
        assert!(msg.contains("HTTP 403"));
        assert!(msg.contains("API key expired"));

        let array_err_json = r#"[{"error":{"code":400,"message":"Invalid argument in request","status":"INVALID_ARGUMENT"}}]"#;
        let msg_arr = format_api_error(reqwest::StatusCode::BAD_REQUEST, array_err_json);
        assert!(msg_arr.contains("HTTP 400"));
        assert!(msg_arr.contains("Invalid argument in request"));

        // Empty-body HTTP 200 SSE rejection for Gemini
        let http = build_test_http_client();
        let cancel = AtomicBool::new(false);
        let empty_resp = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let (base, _) = spawn_mock_http_server_capturing(empty_resp.to_string()).await;
        let cfg = gemini_test_config(base, "AIzaSyEmpty", "gemini-2.5-flash");
        let err = call_gemini_generate_content_sse(
            &http,
            &cfg,
            "sys",
            vec![json!({"role":"user","parts":[{"text":"hi"}]})],
            Vec::new(),
            &cancel,
            |_| {},
        )
        .await
        .err()
        .expect("empty HTTP 200 Gemini SSE must fail");
        assert!(err.contains("HTTP 200") && err.contains("rỗng"));
    }

    #[tokio::test]
    async fn openai_images_404_falls_back_to_chat_completions_data_uri() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let http = build_test_http_client();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fallback server");
        let addr = listener.local_addr().expect("addr");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        tokio::spawn(async move {
            for idx in 0..2 {
                if let Ok((mut socket, _)) = listener.accept().await {
                    let mut buf = [0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let _ = tx.send(req_str);
                    if idx == 0 {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    } else {
                        let body = r#"{"choices":[{"message":{"role":"assistant","content":"Đây là ảnh của bạn:\n![image](data:image/jpeg;base64,QUFB)"}}]}"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                    let _ = socket.shutdown().await;
                }
            }
        });

        let cfg = AiRuntimeConfig {
            base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
            api_key: "sk-test-fallback".to_string(),
            model: "gemini-4-hydrogen-medium".to_string(),
            wire_api: "responses".to_string(),
            ..Default::default()
        };

        let acc = call_openai_image_generation_with_fallback(&http, &cfg, "vẽ con mèo")
            .await
            .expect("fallback should succeed");
        assert_eq!(acc.image_b64.as_deref(), Some("QUFB"));
        assert_eq!(acc.text, "Đây là ảnh của bạn:");

        let req1 = rx.recv().await.expect("req1");
        let req2 = rx.recv().await.expect("req2");
        assert!(req1.starts_with("POST /v1/images/generations HTTP/1.1"));
        assert!(req2.starts_with("POST /v1/chat/completions HTTP/1.1"));
        assert!(req2.contains("gemini-3.1-flash-image"));
    }
}
