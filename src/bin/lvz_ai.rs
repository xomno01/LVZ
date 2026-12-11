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
const MAX_SSE_BODY_BYTES: usize = 32 * 1024 * 1024;
const DOC_CHUNK_CHARS: usize = 20_000;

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
            model: "gpt-4.1".to_string(),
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
    req = req.bearer_auth(key);
    for (k, v) in &cfg.custom_headers {
        let kn = k.trim();
        let vn = v.trim();
        if kn.is_empty() || kn.eq_ignore_ascii_case("authorization") {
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

pub fn format_api_error(status: reqwest::StatusCode, body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let err_obj = parsed
        .as_ref()
        .and_then(|v| v.get("error").or(Some(v)));
    let code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    let msg = err_obj
        .and_then(|e| e.get("message"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim();
    let detail = if !msg.is_empty() {
        msg.to_string()
    } else {
        body.trim().chars().take(260).collect()
    };

    if code == "client_not_allowed" {
        return format!(
            "Máy chủ API từ chối ứng dụng chat bên thứ ba (HTTP 403 client_not_allowed). Hãy dùng API key/Base URL cho phép app desktop gọi trực tiếp (như OpenAI chính chủ, OpenRouter hoặc gateway đã bật quyền). Chi tiết: {detail}"
        );
    }
    match status.as_u16() {
        401 => format!("API key không hợp lệ hoặc đã hết hạn (HTTP 401): {detail}"),
        403 => format!("Không có quyền truy cập model/API (HTTP 403): {detail}"),
        404 => format!("Không tìm thấy endpoint hoặc model này trên máy chủ (HTTP 404): {detail}"),
        429 => format!("Vượt giới hạn tần suất hoặc hết quota API (HTTP 429): {detail}"),
        _ => format!("Lỗi API HTTP {status}: {detail}"),
    }
}

pub fn parse_models_catalog(json_text: &str) -> Result<Vec<Value>, String> {
    let v: Value = serde_json::from_str(json_text)
        .map_err(|e| format!("Danh sách model trả về không phải JSON hợp lệ: {e}"))?;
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
            let msg = val
                .get("error")
                .or_else(|| val.get("response").and_then(|r| r.get("error")))
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("Yêu cầu OpenAI Responses thất bại.");
            return Err(msg.to_string());
        }
        _ => {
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
) {
    let Some(choices) = val.get("choices").and_then(|x| x.as_array()) else {
        return;
    };
    let Some(first) = choices.first() else {
        return;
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
        if s.starts_with('{') {
            Some(s)
        } else {
            None
        }
    }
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
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi JSON từ OpenAI không hợp lệ: {e}"))?;
        let mut accum = ParsedResponseAccum::default();
        process_responses_json_event(&val, &mut accum, &mut on_delta)?;
        return Ok(accum);
    }

    let mut sse = SseParser::new();
    let mut accum = ParsedResponseAccum::default();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối stream OpenAI gián đoạn: {e}"))?
    {
        if cancel.load(Ordering::Acquire) {
            return Err("Đã hủy yêu cầu AI.".to_string());
        }
        let done = sse.push_and_drain(&chunk, |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                return process_responses_json_event(&val, &mut accum, &mut on_delta);
            }
            Ok(false)
        })?;
        if done {
            return Ok(accum);
        }
    }
    if accum.text.is_empty() {
        if let Some(raw_json) = sse.is_plain_json() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                process_responses_json_event(&val, &mut accum, &mut on_delta)?;
            }
        }
    }
    Ok(accum)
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
        let val: Value = serde_json::from_str(&body)
            .map_err(|e| format!("Phản hồi JSON không hợp lệ: {e}"))?;
        let mut accum = ParsedResponseAccum::default();
        process_chat_completions_json_event(&val, &mut accum, &mut on_delta);
        return Ok(accum);
    }

    let mut sse = SseParser::new();
    let mut accum = ParsedResponseAccum::default();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Kết nối stream Chat Completions gián đoạn: {e}"))?
    {
        if cancel.load(Ordering::Acquire) {
            return Err("Đã hủy yêu cầu AI.".to_string());
        }
        let done = sse.push_and_drain(&chunk, |data_str| {
            if let Ok(val) = serde_json::from_str::<Value>(data_str) {
                process_chat_completions_json_event(&val, &mut accum, &mut on_delta);
            }
            Ok(false)
        })?;
        if done {
            return Ok(accum);
        }
    }
    if accum.text.is_empty() {
        if let Some(raw_json) = sse.is_plain_json() {
            if let Ok(val) = serde_json::from_str::<Value>(&raw_json) {
                process_chat_completions_json_event(&val, &mut accum, &mut on_delta);
            }
        }
    }
    Ok(accum)
}

async fn call_images_generations_api(
    http: &reqwest::Client,
    cfg: &AiRuntimeConfig,
    prompt: &str,
) -> Result<Vec<u8>, String> {
    let base = normalized_base_url(&cfg.base_url)?;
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
    let req = apply_auth_headers(http.post(&url).json(&payload), cfg)?;
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Không thể kết nối Images API: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(format_api_error(status, &body));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("Lỗi đọc kết quả tạo ảnh: {e}"))?;
    let val: Value =
        serde_json::from_str(&body).map_err(|e| format!("Phản hồi Images API lỗi: {e}"))?;
    let first = val
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| "Images API không trả về dữ liệu ảnh.".to_string())?;

    if let Some(b64) = first.get("b64_json").and_then(|x| x.as_str()) {
        return B64
            .decode(b64.trim())
            .map_err(|e| format!("Giải mã ảnh base64 thất bại: {e}"));
    }
    if let Some(img_url) = first.get("url").and_then(|x| x.as_str()) {
        let u = img_url.trim();
        if !url_guard::is_safe_http_url(u) {
            return Err("URL ảnh trả về không hợp lệ.".to_string());
        }
        let img_resp = http
            .get(u)
            .send()
            .await
            .map_err(|e| format!("Không tải được ảnh AI vừa tạo: {e}"))?;
        if !img_resp.status().is_success() {
            return Err(format!("Tải ảnh AI thất bại (HTTP {}).", img_resp.status()));
        }
        let bytes = img_resp
            .bytes()
            .await
            .map_err(|e| format!("Lỗi đọc bytes ảnh AI: {e}"))?;
        if bytes.len() > MAX_GENERATED_IMAGE_BYTES {
            return Err("Ảnh AI vượt quá giới hạn 24 MB.".to_string());
        }
        return Ok(bytes.to_vec());
    }
    Err("Images API không trả về `b64_json` hay `url`.".to_string())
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
        extra_text,
        tools,
    } = req;
    let use_responses = cfg.wire_api.trim().eq_ignore_ascii_case("responses")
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
        call_responses_api(http, cfg, instructions, input_items, tools, cancel, on_delta).await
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
        emit_status("Đang gửi yêu cầu tạo hình ảnh tới OpenAI...");
        let mut final_img_bytes: Option<Vec<u8>> = None;
        let mut caption_text = String::new();

        if cfg.wire_api.trim().eq_ignore_ascii_case("responses") {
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
                    if e.contains("client_not_allowed") || e.contains("401") {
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
            match call_images_generations_api(&http, &cfg, prompt.trim()).await {
                Ok(bytes) => final_img_bytes = Some(bytes),
                Err(err) => {
                    emit_event(
                        &tx,
                        json!({ "type": "task_error", "req_id": req_id, "error": err }),
                    );
                    return;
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
    let doc_opt = match attachment_path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(path_str) => {
            emit_status("Đang đọc và phân tích tệp đính kèm...");
            match extract_document(Path::new(path_str)) {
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
            tools.push(json!({ "type": "web_search" }));
            emit_status("Đang tìm kiếm thông tin trực tuyến với OpenAI...");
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
            if cfg.web_search && cfg.wire_api.trim().eq_ignore_ascii_case("responses") && doc_opt.is_none() {
                tools.push(json!({ "type": "web_search" }));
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
                    let base = match normalized_base_url(&cfg.base_url) {
                        Ok(b) => b,
                        Err(err) => {
                            emit_event(
                                &tx,
                                json!({ "type": "models_error", "req_id": req_id, "error": err }),
                            );
                            return;
                        }
                    };
                    let url = format!("{base}/models");
                    let req = match apply_auth_headers(http.get(&url), &cfg) {
                        Ok(r) => r,
                        Err(err) => {
                            emit_event(
                                &tx,
                                json!({ "type": "models_error", "req_id": req_id, "error": err }),
                            );
                            return;
                        }
                    };
                    match req.send().await {
                        Ok(resp) => {
                            let status = resp.status();
                            let body = resp.text().await.unwrap_or_default();
                            if !status.is_success() {
                                let err = format_api_error(status, &body);
                                emit_event(
                                    &tx,
                                    json!({ "type": "models_error", "req_id": req_id, "error": err }),
                                );
                                return;
                            }
                            match parse_models_catalog(&body) {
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
                        }
                        Err(e) => {
                            emit_event(
                                &tx,
                                json!({
                                    "type": "models_error",
                                    "req_id": req_id,
                                    "error": format!("Không thể tải danh sách models: {e}")
                                }),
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

    #[test]
    fn format_api_error_surfaces_client_not_allowed_clearly() {
        let body = r#"{"error":{"code":"client_not_allowed","message":"Only coding clients supported","type":"permission_error"}}"#;
        let msg = format_api_error(reqwest::StatusCode::FORBIDDEN, body);
        assert!(msg.contains("403 client_not_allowed"));
        assert!(msg.contains("Only coding clients supported"));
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
}
