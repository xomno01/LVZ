//! Native Zalo Desktop `call-v2` Named Pipe bridge & VoIP signaling mapper.
//!
//! Official Zalo PC (`26.11.20.3672`) runs 1-1 audio/video and group calls inside
//! `ZaloCall.exe` (`plugins\capture\ZaloCall.exe`), bridged over two encrypted Windows
//! Named Pipes (`call-v2` in `main-dist/main.js` and `OU7N` / `dThN` / `fBUP` in
//! `default-login-main-startup-shared-worker`).
//!
//! Wire framing:
//! - Transport cipher: AES-128-CBC with PKCS#7 padding, zero IV, lowercase hex.
//! - Each frame is terminated by `$`.
//! - Host creates two unique per-process duplex named pipes (`PipeLVZCallRecv_*`,
//!   `PipeLVZCallSend_*`) and passes `[recv_pipe, send_pipe]` to `ZaloCall.exe`.

use crate::config::{API_VERSION, CALL_V2_TRANSPORT_AES_KEY_B64};
use crate::crypto::{aes_cbc_decrypt, aes_cbc_encrypt};
use crate::models::SessionInfo;
use crate::win_native::CallJobObject;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::sync::{mpsc, oneshot};

const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;
const MAX_PENDING_OUTGOING: usize = 128;

static NEXT_SPAWN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct CallPartner {
    pub id: String,
    pub avatar: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub struct GroupCallInfo {
    pub id: String,
    pub name: String,
    pub avatar: String,
    pub max_users: u32,
}

#[derive(Debug, Clone)]
pub enum CallBridgeEvent {
    NativeReady,
    CallStateChanged { in_call: bool, raw_state: String },
    SendSignal { command: i64, data: Value },
    Request { command: String, data: Value },
    DeviceListReceived(Value),
    Log(String),
    Exited { reason: String },
}

fn transport_aes_key() -> Result<Vec<u8>, String> {
    let key = B64
        .decode(CALL_V2_TRANSPORT_AES_KEY_B64)
        .map_err(|e| format!("Invalid call-v2 AES key base64: {e}"))?;
    if key.len() != 16 {
        return Err(format!("Expected 16-byte call-v2 AES key, got {}", key.len()));
    }
    Ok(key)
}

/// Encrypts a JSON IPC payload matching Zalo PC `vqv6.encrypt` (AES-128-CBC, zero IV, lowercase hex).
pub fn encrypt_ipc_frame(plaintext: &str) -> Result<String, String> {
    let key = transport_aes_key()?;
    let ct = aes_cbc_encrypt(&key, plaintext.as_bytes())?;
    Ok(hex::encode(ct))
}

/// Decrypts a `$`-delimited hex IPC frame matching Zalo PC `vqv6.decrypt` + NUL stripping.
pub fn decrypt_ipc_frame(hex_chunk: &str) -> Result<String, String> {
    let key = transport_aes_key()?;
    let raw = hex::decode(hex_chunk.trim()).map_err(|e| format!("Invalid IPC hex frame: {e}"))?;
    let plain = aes_cbc_decrypt(&key, &raw)?;
    let utf8 = String::from_utf8(plain).map_err(|e| format!("Invalid IPC UTF-8: {e}"))?;
    Ok(utf8.replace('\0', ""))
}

pub fn encode_wire_message(val: &Value) -> Result<Vec<u8>, String> {
    let mut enc = encrypt_ipc_frame(&val.to_string())?;
    enc.push('$');
    Ok(enc.into_bytes())
}

/// Incremental `$`-delimited stream decoder for encrypted `call-v2` pipe traffic.
#[derive(Default)]
pub struct IpcFrameDecoder {
    buf: Vec<u8>,
}

impl IpcFrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, data: &[u8]) -> Vec<Result<Value, String>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'$') {
            let chunk: Vec<u8> = self.buf.drain(..=pos).collect();
            let raw = &chunk[..pos];
            if raw.is_empty() {
                continue;
            }
            match std::str::from_utf8(raw) {
                Ok(s) if s.trim().is_empty() => {}
                Ok(s) => match decrypt_ipc_frame(s) {
                    Ok(json_str) => match serde_json::from_str::<Value>(&json_str) {
                        Ok(val) => out.push(Ok(val)),
                        Err(e) => out.push(Err(format!("Invalid IPC JSON: {e}"))),
                    },
                    Err(e) => out.push(Err(e)),
                },
                Err(e) => out.push(Err(format!("Non-UTF8 IPC hex chunk: {e}"))),
            }
        }
        if self.buf.len() > MAX_IPC_FRAME_BYTES {
            self.buf.clear();
            out.push(Err(format!(
                "IPC frame exceeded {} MiB buffer limit",
                MAX_IPC_FRAME_BYTES / (1024 * 1024)
            )));
        }
        out
    }
}

/// Parses `"Zalo-26.11.20"` / `"Zalo-26.9.10"` version folder names numerically.
pub fn parse_zalo_version_tuple(name: &str) -> Option<Vec<u32>> {
    if name.len() <= 5 || !name[..5].eq_ignore_ascii_case("zalo-") {
        return None;
    }
    let ver_part = &name[5..];
    if ver_part.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in ver_part.split('.') {
        if seg.is_empty() {
            return None;
        }
        let n = seg.parse::<u32>().ok()?;
        parts.push(n);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn is_valid_nonempty_file(path: &Path) -> bool {
    path.is_file()
        && std::fs::metadata(path)
            .map(|m| m.len() > 0)
            .unwrap_or(false)
}

/// Locates `ZaloCall.exe` without bundling proprietary VNG binaries:
/// 1. `<exe_dir>\plugins\capture\ZaloCall.exe`
/// 2. Highest versioned `<local_app_data>\Programs\Zalo\Zalo-*\plugins\capture\ZaloCall.exe`
/// 3. Fallback `<local_app_data>\Programs\Zalo\plugins\capture\ZaloCall.exe`
pub fn locate_zalo_call_exe_in(
    exe_dir: Option<&Path>,
    local_app_data: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(dir) = exe_dir {
        let local_copy = dir.join("plugins").join("capture").join("ZaloCall.exe");
        if is_valid_nonempty_file(&local_copy) {
            return Some(local_copy);
        }
    }

    if let Some(lad) = local_app_data {
        let zalo_root = lad.join("Programs").join("Zalo");
        if let Ok(entries) = std::fs::read_dir(&zalo_root) {
            let mut candidates: Vec<(Vec<u32>, String, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(fname) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let Some(ver) = parse_zalo_version_tuple(&fname) else {
                    continue;
                };
                let exe = path.join("plugins").join("capture").join("ZaloCall.exe");
                if is_valid_nonempty_file(&exe) {
                    candidates.push((ver, fname, exe));
                }
            }
            candidates.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| Ordering::reverse(a.1.cmp(&b.1)))
            });
            if let Some((_, _, best)) = candidates.into_iter().next() {
                return Some(best);
            }
        }

        let fallback = zalo_root.join("plugins").join("capture").join("ZaloCall.exe");
        if is_valid_nonempty_file(&fallback) {
            return Some(fallback);
        }
    }

    None
}

pub fn locate_zalo_call_exe() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    locate_zalo_call_exe_in(exe_dir.as_deref(), local_app_data.as_deref())
}

/// Builds the `init` or `updateLocal` payload matching `OU7N.getInitialData` in `shared-worker`.
pub fn build_init_payload(session: &SessionInfo, data_dir: &Path, command: &str) -> Value {
    let log_path = data_dir.join("call.log");
    let zrtc_log_path = data_dir.join("zrtc.log");
    let dump_path = data_dir.join("crash.dmp");
    let local_name = if session.display_name.trim().is_empty() {
        session.uid.clone()
    } else {
        session.display_name.clone()
    };

    json!({
        "type": "update",
        "command": command,
        "data": {
            "local": {
                "id": session.uid,
                "avatar": session.self_avatar_url,
                "name": local_name,
            },
            "osInfo": "Windows_NT_10.0_win32_x64;x64;0",
            "mainWindowId": session.uid,
            "logPath": log_path.to_string_lossy().to_string(),
            "zrtcLogPath": zrtc_log_path.to_string_lossy().to_string(),
            "dumpPath": dump_path.to_string_lossy().to_string(),
            "clientVersion": API_VERSION,
            "language": "vi",
            "timeoutMakeCall2ZRtp": 0,
            "enablePreviewDeviceOutgoing": true,
            "enablePreviewDeviceIncall": true,
            "enableUnstableConnecting": true,
            "autoAudioInput": true,
            "autoAudioOutput": true,
            "defaultAudInputDevice": null,
            "defaultAudOutputDevice": null,
            "defaultVidDevice": null,
            "receiveCallWhileNoMicrophoneDetected": true,
            "receiveCallWhileNoSpeakerDetected": true,
        }
    })
}

/// Builds the `makeCall` request sent to `ZaloCall.exe`:
/// `type`: 1 = 1-1 Audio, 3 = 1-1 Video, 5 = Group Audio, 6 = Group Video.
pub fn build_make_call_payload(
    partners: &[CallPartner],
    is_group: bool,
    is_video: bool,
    group_info: Option<&GroupCallInfo>,
) -> Value {
    let call_type: u32 = match (is_group, is_video) {
        (false, false) => 1,
        (false, true) => 3,
        (true, false) => 5,
        (true, true) => 6,
    };
    let partner_arr: Vec<Value> = partners
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "avatar": p.avatar,
                "name": p.name,
            })
        })
        .collect();
    let group_val = match group_info {
        Some(g) => json!({
            "id": g.id,
            "name": g.name,
            "avatar": g.avatar,
            "maxUsers": g.max_users,
        }),
        None => Value::Null,
    };

    json!({
        "type": "request",
        "command": "makeCall",
        "data": {
            "partner": partner_arr,
            "type": call_type,
            "groupInfo": group_val,
        }
    })
}

fn parse_embedded_json_if_string(val: Value) -> Value {
    if let Value::String(ref s) = val {
        let trimmed = s.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return parsed;
            }
        }
    }
    val
}

fn json_val_to_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Validates and enriches an incoming WS `voip` control frame for `ZaloCall.exe`
/// (drops events older than 60s; adds `inCallStatus` on incoming call requests).
pub fn prepare_voip_control_payload(
    ctrl_content: &Value,
    in_call: bool,
    now_ms: i64,
) -> Option<Value> {
    let mut obj = match ctrl_content {
        Value::Object(m) => m.clone(),
        _ => return None,
    };

    if let Some(data_val) = obj.get("data").cloned() {
        let parsed_data = parse_embedded_json_if_string(data_val);
        if let Some(ts) = parsed_data.get("ts").and_then(json_val_to_i64) {
            if ts > 1_000_000_000_000 && now_ms - ts > 60_000 {
                return None;
            }
        }
        obj.insert("data".to_string(), parsed_data);
    }

    let act = obj.get("act").and_then(|v| v.as_str()).unwrap_or("");
    if act == "request" || act == "group_request" {
        obj.insert(
            "inCallStatus".to_string(),
            if in_call {
                Value::String("zalo".to_string())
            } else {
                Value::Null
            },
        );
    }

    Some(json!({
        "type": "control",
        "data": Value::Object(obj),
    }))
}

fn pick_or_null(data: &Value, key: &str) -> Value {
    data.get(key).cloned().unwrap_or(Value::Null)
}

fn is_truthy_non_empty(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().map(|v| v != 0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

/// Maps numeric `sendSignal` command IDs from `ZaloCall.exe` to verified Zalo
/// `/api/voicecall/*` paths and exact encrypted JSON payloads (`OU7N` + `dThN`/`fBUP`).
pub fn build_voicecall_signal_request(
    command: i64,
    data: &Value,
    imei: &str,
) -> Result<(&'static str, Value), String> {
    let payload = match command {
        401 => {
            let codec = match data.get("codec") {
                Some(v) if !v.is_null() => v.clone(),
                _ => Value::String("[]".to_string()),
            };
            json!({
                "calleeId": pick_or_null(data, "calleeId"),
                "callId": pick_or_null(data, "callId"),
                "codec": codec,
                "typeRequest": pick_or_null(data, "type"),
                "imei": imei,
            })
        }
        416 => {
            let mut obj = serde_json::Map::new();
            obj.insert("calleeId".into(), pick_or_null(data, "calleeId"));
            obj.insert("rtcpAddress".into(), pick_or_null(data, "rtcpAddress"));
            obj.insert("rtpAddress".into(), pick_or_null(data, "rtpAddress"));
            obj.insert("codec".into(), pick_or_null(data, "codec"));
            obj.insert("session".into(), pick_or_null(data, "session"));
            obj.insert("callId".into(), pick_or_null(data, "callId"));
            obj.insert("imei".into(), Value::String(imei.to_string()));
            if let Some(ext) = data.get("extendData") {
                if is_truthy_non_empty(ext) {
                    obj.insert("extendData".into(), ext.clone());
                    obj.insert("subCommand".into(), json!(3));
                }
            }
            Value::Object(obj)
        }
        407 => json!({
            "callerId": pick_or_null(data, "callerId"),
            "callId": pick_or_null(data, "callId"),
            "status": 0,
            "imei": imei,
        }),
        408 => json!({
            "calleeId": pick_or_null(data, "calleeId"),
            "callId": pick_or_null(data, "callId"),
            "status": 0,
            "imei": imei,
        }),
        402 => {
            let codec = data
                .get("codec")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let mut obj = serde_json::Map::new();
            obj.insert("callerId".into(), pick_or_null(data, "callerId"));
            obj.insert("callId".into(), pick_or_null(data, "callId"));
            obj.insert("status".into(), pick_or_null(data, "status"));
            obj.insert("codec".into(), codec);
            obj.insert("rtcpAddress".into(), pick_or_null(data, "rtcpAddress"));
            obj.insert("rtpAddress".into(), pick_or_null(data, "rtpAddress"));
            obj.insert("session_id".into(), pick_or_null(data, "session"));
            if let Some(ext) = data.get("extendData") {
                if is_truthy_non_empty(ext) {
                    obj.insert("extendData".into(), ext.clone());
                    obj.insert("subCommand".into(), json!(3));
                }
            }
            Value::Object(obj)
        }
        405 => json!({
            "callerId": pick_or_null(data, "toId"),
            "callId": pick_or_null(data, "callId"),
            "callType": pick_or_null(data, "callType"),
            "status": 0,
            "imei": imei,
        }),
        406 => json!({
            "call_id": pick_or_null(data, "callId"),
            "partner_id": pick_or_null(data, "partnerId"),
            "status": pick_or_null(data, "status"),
            "logdata": pick_or_null(data, "data"),
            "duration": pick_or_null(data, "duration"),
            "role": pick_or_null(data, "role"),
            "imei": imei,
        }),
        409 => json!({
            "uidTo": pick_or_null(data, "toId"),
            "callId": pick_or_null(data, "callId"),
            "status": 3,
            "imei": imei,
        }),
        411..=414 => json!({
            "toId": pick_or_null(data, "toId"),
        }),
        12006 => json!({
            "calleeId": pick_or_null(data, "calleeId"),
            "callId": pick_or_null(data, "callId"),
            "isOnCam": pick_or_null(data, "isOnCam"),
            "isOnMic": pick_or_null(data, "isOnMic"),
            "data": pick_or_null(data, "data"),
        }),
        12056 => data.clone(),
        12064 => json!({
            "uidTo": pick_or_null(data, "uidTo"),
            "callId": pick_or_null(data, "callId"),
            "status": pick_or_null(data, "status"),
        }),
        12433 => json!({
            "groupId": pick_or_null(data, "groupId"),
            "callId": pick_or_null(data, "callId"),
            "typeRequest": pick_or_null(data, "typeRequest"),
            "data": pick_or_null(data, "data"),
            "partners": pick_or_null(data, "partners"),
        }),
        12434 => json!({
            "calleeId": pick_or_null(data, "calleeId"),
            "callId": pick_or_null(data, "callId"),
            "callType": pick_or_null(data, "callType"),
            "data": pick_or_null(data, "data"),
            "session": pick_or_null(data, "session"),
            "partners": pick_or_null(data, "partners"),
            "groupId": pick_or_null(data, "groupId"),
        }),
        12435 => json!({
            "calleeId": pick_or_null(data, "calleeId"),
            "callId": pick_or_null(data, "callId"),
            "callType": pick_or_null(data, "callType"),
            "hostCall": pick_or_null(data, "hostCall"),
            "data": pick_or_null(data, "data"),
            "session": pick_or_null(data, "session"),
            "partners": pick_or_null(data, "partners"),
        }),
        12436..=12439 => json!({
            "calleeId": pick_or_null(data, "calleeId"),
            "callId": pick_or_null(data, "callId"),
            "callType": pick_or_null(data, "callType"),
            "hostCall": pick_or_null(data, "hostCall"),
            "data": pick_or_null(data, "data"),
            "partners": pick_or_null(data, "partners"),
        }),
        12445 => json!({
            "callId": pick_or_null(data, "callId"),
            "hostCall": pick_or_null(data, "hostCall"),
            "callType": pick_or_null(data, "callType"),
        }),
        12446 => json!({
            "callId": pick_or_null(data, "callId"),
            "callType": pick_or_null(data, "callType"),
            "data": pick_or_null(data, "data"),
            "duration": pick_or_null(data, "duration"),
            "hostCall": pick_or_null(data, "hostCall"),
            "partners": pick_or_null(data, "partners"),
            "status": pick_or_null(data, "status"),
            "joinTime": pick_or_null(data, "joinTime"),
        }),
        12447 => json!({
            "callId": pick_or_null(data, "callId"),
            "hostCall": pick_or_null(data, "hostCall"),
            "callType": pick_or_null(data, "callType"),
            "status": pick_or_null(data, "status"),
            "data": pick_or_null(data, "data"),
        }),
        12097 | 12098 => json!({
            "callId": pick_or_null(data, "callId"),
            "hostCall": pick_or_null(data, "hostCall"),
            "userId": pick_or_null(data, "userId"),
            "callstate": pick_or_null(data, "callState"),
            "audiostate": pick_or_null(data, "audioState"),
            "videostate": pick_or_null(data, "videoState"),
            "params": pick_or_null(data, "params"),
        }),
        12043 => json!({
            "userId": pick_or_null(data, "userId"),
            "callId": pick_or_null(data, "callId"),
            "hostCall": pick_or_null(data, "hostCall"),
            "status": pick_or_null(data, "status"),
            "srcJoinCall": pick_or_null(data, "srcJoinCall"),
            "audiostate": pick_or_null(data, "audioState"),
            "videostate": pick_or_null(data, "videoState"),
            "data": pick_or_null(data, "data"),
        }),
        12044 => json!({
            "userId": pick_or_null(data, "userId"),
            "callId": pick_or_null(data, "callId"),
            "hostCall": pick_or_null(data, "hostCall"),
            "status": pick_or_null(data, "status"),
            "audiostate": pick_or_null(data, "audioState"),
            "videostate": pick_or_null(data, "videoState"),
            "data": pick_or_null(data, "data"),
        }),
        other => return Err(format!("Unsupported voicecall signal command: {other}")),
    };

    let path = match command {
        401 => "/api/voicecall/requestcall",
        416 => "/api/voicecall/request",
        407 => "/api/voicecall/ringring",
        408 => "/api/voicecall/answerack",
        402 => "/api/voicecall/answer",
        405 => "/api/voicecall/cancel",
        406 => "/api/voicecall/logendcall",
        409 => "/api/voicecall/endcall",
        411 => "/api/voicecall/holdreq",
        412 => "/api/voicecall/holdresp",
        413 => "/api/voicecall/unholdreq",
        414 => "/api/voicecall/unholdresp",
        12006 => "/api/voicecall/conf",
        12056 => "/api/voicecall/requestaudio2video",
        12064 => "/api/voicecall/requestsharescreen",
        12433 => "/api/voicecall/group/requestcall",
        12434 => "/api/voicecall/group/request",
        12435 => "/api/voicecall/group/adduser",
        12436 => "/api/voicecall/group/answer",
        12437 => "/api/voicecall/group/cancel",
        12438 => "/api/voicecall/group/endcall",
        12439 => "/api/voicecall/group/ringring",
        12445 => "/api/voicecall/group/state",
        12446 => "/api/voicecall/group/finish",
        12447 => "/api/voicecall/group/notify",
        12097 => "/api/voicecall/group/ping",
        12098 => "/api/voicecall/group/broadcast",
        12043 => "/api/voicecall/group/join",
        12044 => "/api/voicecall/group/sharescreen",
        _ => unreachable!(),
    };

    Ok((path, payload))
}

fn is_valid_call_id(v: &Value) -> bool {
    match v {
        Value::Number(n) => n
            .as_i64()
            .map(|x| x != 0)
            .or_else(|| n.as_u64().map(|x| x != 0))
            .unwrap_or(false),
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && t != "0"
        }
        _ => false,
    }
}

fn val_to_nonempty_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_call_id(obj: &Value) -> Option<Value> {
    obj.get("callId")
        .or_else(|| obj.get("call_id"))
        .filter(|v| is_valid_call_id(v))
        .cloned()
}

fn same_call_id(saved: &Option<Value>, incoming: Option<&Value>) -> bool {
    let Some(inc) = incoming.filter(|v| is_valid_call_id(v)) else {
        return true;
    };
    let Some(sav) = saved.as_ref() else {
        return true;
    };
    val_to_nonempty_str(sav) == val_to_nonempty_str(inc)
}

/// Tracks active VoIP call metadata so LVZ can send the remote hangup/cancel/reject
/// signal when terminating a call via LVZ UI or app shutdown/logout.
#[derive(Debug, Default, Clone)]
pub struct ActiveCallTracker {
    active: bool,
    call_id: Option<Value>,
    peer_id: String,
    is_group: bool,
    is_caller: bool,
    is_video: bool,
    connected: bool,
    group_id: Option<String>,
    host_call: Option<String>,
    partners: Value,
    group_call_type: Option<Value>,
    hangup_signal_sent: bool,
    remote_ended: bool,
}

impl ActiveCallTracker {
    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn clear_if_matching(&mut self, command: i64, call_id: Option<&Value>) {
        if !self.active || self.connected {
            return;
        }
        let matches_group = match command {
            401 | 416 => !self.is_group,
            12433 | 12434 => self.is_group,
            _ => return,
        };
        if !matches_group {
            return;
        }
        if self.call_id.is_none() || same_call_id(&self.call_id, call_id) {
            self.clear();
        }
    }

    pub fn on_outgoing_start(
        &mut self,
        peer_or_group_id: &str,
        is_group: bool,
        is_video: bool,
        self_uid: &str,
    ) {
        *self = Self {
            active: true,
            is_group,
            is_caller: true,
            is_video,
            group_id: if is_group {
                Some(peer_or_group_id.to_string())
            } else {
                None
            },
            host_call: if is_group && !self_uid.is_empty() {
                Some(self_uid.to_string())
            } else {
                None
            },
            peer_id: if is_group {
                String::new()
            } else {
                peer_or_group_id.to_string()
            },
            ..Self::default()
        };
    }

    pub fn on_incoming_voip_control(&mut self, wire_msg: &Value) {
        let ctrl = &wire_msg["data"];
        let act = ctrl.get("act").and_then(|v| v.as_str()).unwrap_or("");
        let inner = &ctrl["data"];
        let cid = inner.get("callId").or_else(|| inner.get("call_id"));

        match act {
            "request" if !self.active || self.remote_ended => {
                self.clear();
                self.active = true;
                self.is_group = false;
                self.is_caller = false;
                if let Some(c) = cid.filter(|v| is_valid_call_id(v)) {
                    self.call_id = Some(c.clone());
                }
                if let Some(peer) = inner
                    .get("callerId")
                    .or_else(|| inner.get("uidN"))
                    .or_else(|| inner.get("uidFrom"))
                    .or_else(|| inner.get("userId"))
                    .and_then(val_to_nonempty_str)
                {
                    self.peer_id = peer;
                }
                self.is_video = inner
                    .get("callType")
                    .or_else(|| inner.get("type"))
                    .and_then(json_val_to_i64)
                    .is_some_and(|t| matches!(t, 3 | 6));
            }
            "group_request" if !self.active || self.remote_ended => {
                self.clear();
                self.active = true;
                self.is_group = true;
                self.is_caller = false;
                if let Some(c) = cid.filter(|v| is_valid_call_id(v)) {
                    self.call_id = Some(c.clone());
                }
                self.host_call = inner
                    .get("hostCall")
                    .or_else(|| inner.get("callerId"))
                    .or_else(|| inner.get("uidN"))
                    .and_then(val_to_nonempty_str);
                self.group_id = inner.get("groupId").and_then(val_to_nonempty_str);
                if let Some(p) = inner.get("partners").filter(|v| !v.is_null()) {
                    self.partners = p.clone();
                }
                let ct = inner.get("callType").or_else(|| inner.get("type"));
                self.group_call_type = ct.filter(|v| !v.is_null()).cloned();
                self.is_video = ct
                    .and_then(json_val_to_i64)
                    .is_some_and(|t| matches!(t, 3 | 6));
            }
            "answer" if self.active && !self.is_group && same_call_id(&self.call_id, cid) => {
                match inner.get("status").and_then(json_val_to_i64) {
                    Some(0) | None => self.connected = true,
                    Some(1 | 3 | 5) => self.remote_ended = true,
                    _ => {}
                }
            }
            "group_answer" if self.active && self.is_group && same_call_id(&self.call_id, cid) => {
                self.connected = true;
            }
            "endcall" | "cancel" | "group_endcall" | "group_cancel"
                if self.active && same_call_id(&self.call_id, cid) =>
            {
                self.remote_ended = true;
            }
            _ => {}
        }
    }

    pub fn on_send_signal(&mut self, command: i64, data: &Value) {
        let incoming_cid = extract_call_id(data);
        match command {
            401 | 416 => {
                if self.active && !self.remote_ended && !self.hangup_signal_sent {
                    if self.is_group
                        || (self.call_id.is_some()
                            && incoming_cid.is_some()
                            && !same_call_id(&self.call_id, incoming_cid.as_ref()))
                    {
                        return;
                    }
                    if command == 401 && self.connected {
                        self.clear();
                    }
                } else {
                    self.clear();
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                self.active = true;
                self.is_group = false;
                self.is_caller = true;
                self.connected = false;
                self.remote_ended = false;
                self.hangup_signal_sent = false;
                if let Some(callee) = data.get("calleeId").and_then(val_to_nonempty_str) {
                    self.peer_id = callee;
                }
                if command == 401 {
                    match data.get("type").and_then(json_val_to_i64) {
                        Some(3) => self.is_video = true,
                        Some(1) => self.is_video = false,
                        _ => {}
                    }
                }
            }
            407 => {
                if self.active && !self.remote_ended {
                    if self.is_group
                        || (self.call_id.is_some()
                            && !same_call_id(&self.call_id, incoming_cid.as_ref()))
                    {
                        return;
                    }
                } else {
                    self.clear();
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                self.active = true;
                self.is_group = false;
                self.is_caller = false;
                if let Some(caller) = data.get("callerId").and_then(val_to_nonempty_str) {
                    self.peer_id = caller;
                }
            }
            408 => {
                if self.active && !self.remote_ended {
                    if self.is_group
                        || (self.call_id.is_some()
                            && !same_call_id(&self.call_id, incoming_cid.as_ref()))
                    {
                        return;
                    }
                } else {
                    self.clear();
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                self.active = true;
                self.is_group = false;
                self.connected = true;
                if let Some(callee) = data.get("calleeId").and_then(val_to_nonempty_str) {
                    self.peer_id = callee;
                }
            }
            402 => {
                let status = data.get("status").and_then(json_val_to_i64);
                if self.active && !self.remote_ended {
                    if self.is_group
                        || self.is_caller
                        || (self.call_id.is_some()
                            && (incoming_cid.is_none()
                                || !same_call_id(&self.call_id, incoming_cid.as_ref())))
                    {
                        return;
                    }
                } else if status != Some(0) {
                    return;
                } else {
                    self.clear();
                    self.active = true;
                    self.is_group = false;
                    self.is_caller = false;
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                if let Some(caller) = data.get("callerId").and_then(val_to_nonempty_str) {
                    self.peer_id = caller;
                }
                match status {
                    Some(0) => self.connected = true,
                    Some(_) => self.hangup_signal_sent = true,
                    None => {}
                }
            }
            405 | 409 | 12437 | 12438 => {
                let expected_group = matches!(command, 12437 | 12438);
                if self.active
                    && self.is_group == expected_group
                    && same_call_id(&self.call_id, incoming_cid.as_ref())
                {
                    self.hangup_signal_sent = true;
                }
            }
            12433 | 12434 => {
                if self.active && !self.remote_ended && !self.hangup_signal_sent {
                    if !self.is_group
                        || (self.call_id.is_some()
                            && incoming_cid.is_some()
                            && !same_call_id(&self.call_id, incoming_cid.as_ref()))
                    {
                        return;
                    }
                    if command == 12433 && self.connected {
                        self.clear();
                    }
                } else {
                    self.clear();
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                self.active = true;
                self.is_group = true;
                self.is_caller = true;
                self.connected = false;
                self.remote_ended = false;
                self.hangup_signal_sent = false;
                if let Some(gid) = data.get("groupId").and_then(val_to_nonempty_str) {
                    self.group_id = Some(gid);
                }
                if let Some(p) = data.get("partners").filter(|v| !v.is_null()) {
                    self.partners = p.clone();
                }
                if let Some(ct) = data
                    .get("callType")
                    .or_else(|| data.get("typeRequest"))
                    .filter(|v| !v.is_null())
                {
                    self.group_call_type = Some(ct.clone());
                    if json_val_to_i64(ct) == Some(6) {
                        self.is_video = true;
                    }
                }
            }
            12436 => {
                if self.active && !self.remote_ended {
                    if !self.is_group
                        || (self.call_id.is_some()
                            && !same_call_id(&self.call_id, incoming_cid.as_ref()))
                    {
                        return;
                    }
                } else {
                    self.clear();
                }
                if let Some(cid) = incoming_cid {
                    self.call_id = Some(cid);
                }
                self.active = true;
                self.is_group = true;
                self.connected = true;
                if let Some(hc) = data.get("hostCall").and_then(val_to_nonempty_str) {
                    self.host_call = Some(hc);
                }
                if let Some(p) = data.get("partners").filter(|v| !v.is_null()) {
                    self.partners = p.clone();
                }
                if let Some(ct) = data.get("callType").filter(|v| !v.is_null()) {
                    self.group_call_type = Some(ct.clone());
                }
            }
            _ => {}
        }
    }

    pub fn on_recv_signal(&mut self, command: i64, data: &Value) {
        if matches!(command, 401 | 12433) {
            let expected_group = command == 12433;
            if self.active
                && !self.remote_ended
                && !self.connected
                && self.is_caller
                && self.is_group == expected_group
            {
                let nested = data.get("data");
                let cid = extract_call_id(data).or_else(|| nested.and_then(extract_call_id));
                if let Some(c) = cid {
                    self.call_id = Some(c);
                }
            }
        }
    }

    fn build_group_hangup_payload(&self, call_id: Value) -> Value {
        let default_ct = json!(if self.is_video { 6 } else { 5 });
        let partners = if self.partners.is_null() {
            json!([])
        } else {
            self.partners.clone()
        };
        json!({
            "calleeId": "",
            "callId": call_id,
            "callType": self.group_call_type.clone().unwrap_or(default_ct),
            "hostCall": self.host_call.clone().unwrap_or_default(),
            "data": "{}",
            "partners": partners,
        })
    }

    pub fn take_hangup_signal(
        &mut self,
        zalo_call_handles_connected_group: bool,
    ) -> Option<(i64, Value)> {
        if !self.active || self.hangup_signal_sent || self.remote_ended {
            return None;
        }
        let call_id = self.call_id.clone()?;
        if !self.is_group {
            if self.peer_id.trim().is_empty() {
                return None;
            }
            self.hangup_signal_sent = true;
            if self.connected {
                return Some((
                    409,
                    json!({
                        "toId": self.peer_id,
                        "callId": call_id,
                    }),
                ));
            }
            if self.is_caller {
                // Verified in ZaloCall.exe serialize_405 (0x00B2B0D9): 0 = 1-1 audio, 1 = 1-1 video.
                let call_type = if self.is_video { 1 } else { 0 };
                return Some((
                    405,
                    json!({
                        "toId": self.peer_id,
                        "callId": call_id,
                        "callType": call_type,
                        "status": 0,
                    }),
                ));
            }
            // Verified in ZaloCall.exe UiCloseEvent (0x00BE90C8): status=3 = incoming call reject.
            return Some((
                402,
                json!({
                    "callerId": self.peer_id,
                    "callId": call_id,
                    "status": 3,
                    "codec": "",
                    "rtcpAddress": "",
                    "rtpAddress": "",
                    "session": "",
                }),
            ));
        }

        if self.connected {
            if zalo_call_handles_connected_group {
                return None;
            }
            self.hangup_signal_sent = true;
            return Some((12438, self.build_group_hangup_payload(call_id)));
        }
        self.hangup_signal_sent = true;
        let cmd = if self.is_caller { 12437 } else { 12438 };
        Some((cmd, self.build_group_hangup_payload(call_id)))
    }
}

struct ActiveCallSession {
    out_tx: mpsc::UnboundedSender<Value>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

/// Manages lazy spawning, encrypted Named Pipe I/O, and clean teardown of `ZaloCall.exe`.
pub struct CallBridge {
    exe_path: Option<PathBuf>,
    init_payload: Option<Value>,
    in_call: bool,
    ev_tx: mpsc::UnboundedSender<CallBridgeEvent>,
    active: Option<ActiveCallSession>,
}

impl CallBridge {
    pub fn new(ev_tx: mpsc::UnboundedSender<CallBridgeEvent>) -> Self {
        let exe_path = locate_zalo_call_exe();
        Self {
            exe_path,
            init_payload: None,
            in_call: false,
            ev_tx,
            active: None,
        }
    }

    pub fn is_available(&self) -> bool {
        self.exe_path.is_some()
    }

    pub fn in_call(&self) -> bool {
        self.in_call
    }

    pub fn set_in_call(&mut self, in_call: bool) {
        self.in_call = in_call;
    }

    pub fn set_init_payload(&mut self, init_payload: Value) {
        self.init_payload = Some(init_payload);
    }

    pub fn refresh_exe_path(&mut self) -> bool {
        if self.exe_path.as_ref().is_some_and(|p| is_valid_nonempty_file(p)) {
            return true;
        }
        self.exe_path = locate_zalo_call_exe();
        self.exe_path.is_some()
    }

    fn reap_finished(&mut self) {
        if let Some(ref active) = self.active {
            if active.task.is_finished() || active.out_tx.is_closed() {
                self.active = None;
                self.in_call = false;
            }
        }
    }

    pub fn is_running(&mut self) -> bool {
        self.reap_finished();
        self.active.is_some()
    }

    /// Sends a frame if `ZaloCall.exe` is currently running (used for `recvSignal`, `response`, `endCall`).
    pub fn send_if_running(&mut self, msg: Value) -> bool {
        self.reap_finished();
        if let Some(ref active) = self.active {
            return active.out_tx.send(msg).is_ok();
        }
        false
    }

    /// Lazily starts `ZaloCall.exe` + Named Pipe bridge if idle, then sends/queues `msg`.
    pub fn send_and_start(&mut self, msg: Value) -> Result<(), String> {
        self.reap_finished();
        if self.active.is_none() {
            if !self.refresh_exe_path() {
                return Err(
                    "Chưa tìm thấy ZaloCall.exe — hãy cài Zalo PC để sử dụng nghe gọi."
                        .to_string(),
                );
            }
            let exe = self.exe_path.clone().ok_or_else(|| {
                "Chưa tìm thấy ZaloCall.exe — hãy cài Zalo PC để sử dụng nghe gọi.".to_string()
            })?;
            let seq = NEXT_SPAWN_SEQ.fetch_add(1, AtomicOrdering::AcqRel);
            let pid = std::process::id();
            let recv_pipe = format!(r"\\.\pipe\PipeLVZCallRecv_{pid}_{seq}");
            let send_pipe = format!(r"\\.\pipe\PipeLVZCallSend_{pid}_{seq}");

            let recv_server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&recv_pipe)
                .map_err(|e| format!("Không tạo được pipe nhận cuộc gọi: {e}"))?;
            let send_server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&send_pipe)
                .map_err(|e| format!("Không tạo được pipe gửi cuộc gọi: {e}"))?;

            let work_dir = exe.parent().unwrap_or_else(|| Path::new("."));
            let mut cmd = tokio::process::Command::new(&exe);
            cmd.args([&recv_pipe, &send_pipe])
                .current_dir(work_dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let child = cmd
                .spawn()
                .map_err(|e| format!("Không khởi chạy được ZaloCall.exe: {e}"))?;
            let call_job = match CallJobObject::new_kill_on_close() {
                Ok(job) => {
                    if let Some(raw_handle) = child.raw_handle() {
                        if let Err(err) = job.assign_process_raw(raw_handle) {
                            let _ = self.ev_tx.send(CallBridgeEvent::Log(format!(
                                "[CALL] Warning: failed to assign ZaloCall.exe to Job Object: {err}"
                            )));
                            None
                        } else {
                            Some(job)
                        }
                    } else {
                        None
                    }
                }
                Err(err) => {
                    let _ = self.ev_tx.send(CallBridgeEvent::Log(format!(
                        "[CALL] Warning: failed to create CallJobObject: {err}"
                    )));
                    None
                }
            };

            let (out_tx, out_rx) = mpsc::unbounded_channel();
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let ev_tx = self.ev_tx.clone();
            let init_payload = self.init_payload.clone();
            let _ = ev_tx.send(CallBridgeEvent::Log(format!(
                "[CALL] Spawned ZaloCall.exe (seq={seq})"
            )));

            let task = tokio::spawn(run_call_session(
                child,
                call_job,
                recv_server,
                send_server,
                init_payload,
                out_rx,
                shutdown_rx,
                ev_tx,
            ));

            self.active = Some(ActiveCallSession {
                out_tx,
                shutdown_tx: Some(shutdown_tx),
                task,
            });
        }

        if let Some(ref active) = self.active {
            active
                .out_tx
                .send(msg)
                .map_err(|_| "Kênh giao tiếp ZaloCall.exe đã đóng.".to_string())?;
        }
        Ok(())
    }

    pub fn shutdown(&mut self) {
        self.in_call = false;
        if let Some(mut active) = self.active.take() {
            if let Some(tx) = active.shutdown_tx.take() {
                let _ = tx.send(());
            }
            // Drop `out_tx` and detach `task` without calling `abort()` so `run_call_session`
            // drains pending outgoing `endCall` frames, kills/awaits `child`, and emits `Exited`.
        }
    }

    pub async fn shutdown_async(&mut self) {
        self.in_call = false;
        if let Some(mut active) = self.active.take() {
            drop(active.out_tx);
            if let Some(tx) = active.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if tokio::time::timeout(Duration::from_millis(1200), &mut active.task)
                .await
                .is_err()
            {
                active.task.abort();
                let _ = active.task.await;
            }
        }
    }
}

impl Drop for CallBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn write_encrypted_msg(
    send_server: &mut tokio::net::windows::named_pipe::NamedPipeServer,
    msg: &Value,
) -> Result<(), String> {
    let bytes = encode_wire_message(msg)?;
    send_server
        .write_all(&bytes)
        .await
        .map_err(|e| format!("Pipe write error: {e}"))?;
    send_server
        .flush()
        .await
        .map_err(|e| format!("Pipe flush error: {e}"))?;
    Ok(())
}

async fn drain_outgoing_on_shutdown(
    out_rx: &mut mpsc::UnboundedReceiver<Value>,
    send_server: &mut tokio::net::windows::named_pipe::NamedPipeServer,
    native_ready: bool,
) -> bool {
    if !native_ready {
        return false;
    }
    let mut wrote_any = false;
    let _ = tokio::time::timeout(Duration::from_millis(180), async {
        while let Ok(msg) = out_rx.try_recv() {
            if write_encrypted_msg(send_server, &msg).await.is_err() {
                return;
            }
            wrote_any = true;
        }
        if !wrote_any {
            if let Ok(Some(msg)) =
                tokio::time::timeout(Duration::from_millis(40), out_rx.recv()).await
            {
                if write_encrypted_msg(send_server, &msg).await.is_ok() {
                    wrote_any = true;
                }
            }
            while let Ok(msg) = out_rx.try_recv() {
                if write_encrypted_msg(send_server, &msg).await.is_err() {
                    break;
                }
                wrote_any = true;
            }
        }
    })
    .await;
    wrote_any
}

#[allow(clippy::too_many_arguments)]
async fn run_call_session(
    mut child: tokio::process::Child,
    call_job: Option<CallJobObject>,
    mut recv_server: tokio::net::windows::named_pipe::NamedPipeServer,
    mut send_server: tokio::net::windows::named_pipe::NamedPipeServer,
    mut init_payload: Option<Value>,
    mut out_rx: mpsc::UnboundedReceiver<Value>,
    mut shutdown_rx: oneshot::Receiver<()>,
    ev_tx: mpsc::UnboundedSender<CallBridgeEvent>,
) {
    let _call_job = call_job;
    let mut exit_reason = "completed".to_string();

    // Phase 1: wait up to 15s for ZaloCall.exe to connect to both Named Pipes.
    let connected = tokio::select! {
        _ = &mut shutdown_rx => {
            exit_reason = "shutdown before pipe connect".to_string();
            false
        }
        status = child.wait() => {
            exit_reason = format!("ZaloCall exited early before connect: {status:?}");
            false
        }
        res = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::try_join!(recv_server.connect(), send_server.connect())
        }) => {
            match res {
                Ok(Ok(((), ()))) => true,
                Ok(Err(e)) => {
                    exit_reason = format!("Pipe connect error: {e}");
                    false
                }
                Err(_) => {
                    exit_reason = "Timed out waiting for ZaloCall.exe pipe connection (15s)".to_string();
                    false
                }
            }
        }
    };

    if connected {
        let mut decoder = IpcFrameDecoder::new();
        let mut read_buf = vec![0u8; 16384];
        let mut native_ready = false;
        let mut pending: VecDeque<Value> = VecDeque::new();

        'session: loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    let drained = drain_outgoing_on_shutdown(&mut out_rx, &mut send_server, native_ready).await;
                    if drained {
                        let _ = tokio::time::timeout(Duration::from_millis(120), child.wait()).await;
                    }
                    exit_reason = "shutdown requested".to_string();
                    break 'session;
                }
                status = child.wait() => {
                    exit_reason = format!("ZaloCall exited: {status:?}");
                    break 'session;
                }
                msg_opt = out_rx.recv() => {
                    match msg_opt {
                        Some(msg) => {
                            if msg.get("command").and_then(|v| v.as_str()) == Some("init") {
                                init_payload = Some(msg.clone());
                            }
                            if native_ready {
                                if let Err(e) = write_encrypted_msg(&mut send_server, &msg).await {
                                    exit_reason = e;
                                    break 'session;
                                }
                            } else {
                                if pending.len() >= MAX_PENDING_OUTGOING {
                                    pending.pop_front();
                                }
                                pending.push_back(msg);
                            }
                        }
                        None => {
                            exit_reason = "outgoing channel closed".to_string();
                            break 'session;
                        }
                    }
                }
                read_res = recv_server.read(&mut read_buf) => {
                    match read_res {
                        Ok(0) => {
                            exit_reason = "recv pipe EOF".to_string();
                            break 'session;
                        }
                        Ok(n) => {
                            for decoded in decoder.push_bytes(&read_buf[..n]) {
                                match decoded {
                                    Ok(msg) => {
                                        let mtype = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                        let mcmd = msg.get("command").and_then(|v| v.as_str()).unwrap_or("");
                                        let data = msg.get("data").cloned().unwrap_or(Value::Null);
                                        match mtype {
                                            "update" => match mcmd {
                                                "native-ready" => {
                                                    let _ = ev_tx.send(CallBridgeEvent::NativeReady);
                                                    if !native_ready {
                                                        native_ready = true;
                                                        if let Some(ref init_msg) = init_payload {
                                                            if let Err(e) = write_encrypted_msg(&mut send_server, init_msg).await {
                                                                exit_reason = e;
                                                                break 'session;
                                                            }
                                                        }
                                                        while let Some(queued) = pending.pop_front() {
                                                            if let Err(e) = write_encrypted_msg(&mut send_server, &queued).await {
                                                                exit_reason = e;
                                                                break 'session;
                                                            }
                                                        }
                                                    }
                                                }
                                                "callState" => {
                                                    let raw_state = data
                                                        .get("state")
                                                        .and_then(|v| v.as_str())
                                                        .unwrap_or("free")
                                                        .to_string();
                                                    let in_call = raw_state != "free";
                                                    let _ = ev_tx.send(CallBridgeEvent::CallStateChanged { in_call, raw_state });
                                                }
                                                "listDevice" => {
                                                    let _ = ev_tx.send(CallBridgeEvent::DeviceListReceived(data));
                                                }
                                                other => {
                                                    let _ = ev_tx.send(CallBridgeEvent::Log(format!(
                                                        "[CALL] ZaloCall update: {other}"
                                                    )));
                                                }
                                            },
                                            "response" => {
                                                if mcmd == "listDevice" {
                                                    let _ = ev_tx.send(CallBridgeEvent::DeviceListReceived(data));
                                                } else {
                                                    let _ = ev_tx.send(CallBridgeEvent::Log(format!(
                                                        "[CALL] ZaloCall response: {mcmd}"
                                                    )));
                                                }
                                            }
                                            "sendSignal" => {
                                                if let Some(cmd_id) = msg.get("command").and_then(json_val_to_i64) {
                                                    let _ = ev_tx.send(CallBridgeEvent::SendSignal {
                                                        command: cmd_id,
                                                        data,
                                                    });
                                                }
                                            }
                                            "request" => {
                                                if mcmd == "killMe" {
                                                    exit_reason = "ZaloCall requested killMe".to_string();
                                                    break 'session;
                                                }
                                                let _ = ev_tx.send(CallBridgeEvent::Request {
                                                    command: mcmd.to_string(),
                                                    data,
                                                });
                                            }
                                            _ => {}
                                        }
                                    }
                                    Err(e) => {
                                        let _ = ev_tx.send(CallBridgeEvent::Log(format!(
                                            "[CALL] Pipe decode error: {e}"
                                        )));
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            exit_reason = format!("recv pipe read error: {e}");
                            break 'session;
                        }
                    }
                }
            }
        }
    }

    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    let _ = ev_tx.send(CallBridgeEvent::CallStateChanged {
        in_call: false,
        raw_state: "free".to_string(),
    });
    let _ = ev_tx.send(CallBridgeEvent::Exited {
        reason: exit_reason,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("lvz_call_test_{label}_{}_{nanos}", std::process::id()))
    }

    fn test_session() -> SessionInfo {
        SessionInfo {
            uid: "10001".to_string(),
            dkey: "dkey".to_string(),
            display_name: "Test User".to_string(),
            phone_number: "0900000000".to_string(),
            self_avatar_url: "https://s120-ava-talk.zdn.vn/a.jpg".to_string(),
            send2me_id: "10001".to_string(),
            imei: "test-imei-123".to_string(),
            zpw_sek: "sek".to_string(),
            zpw_enk: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
            zpw_ws: Vec::new(),
            service_map: HashMap::new(),
            api_type: crate::config::API_TYPE,
            sharefile_restricted_exts: Vec::new(),
            sharefile_chunk_size: 0,
            sharefile_max_bytes: 0,
        }
    }

    #[test]
    fn aes_ipc_matches_nodejs_vector_and_roundtrips() {
        // Exact Node.js vector for {"type":"update","command":"native-ready","data":null}
        let msg = r#"{"type":"update","command":"native-ready","data":null}"#;
        let expected_hex = "d3cb1ae7deeb177344597c0813073c6c9f85fa2587a9b40fc6d1f2ddb62acf875ec47595cb1f84b9deefdd3fca27962f6f6edf608645001045f558e12ef41ea1";
        let actual = encrypt_ipc_frame(msg).expect("encrypt");
        assert_eq!(actual, expected_hex);
        let decoded = decrypt_ipc_frame(&actual).expect("decrypt");
        assert_eq!(decoded, msg);

        // NUL padding stripping test
        let padded = format!("{msg}\0\0");
        let enc_padded = encrypt_ipc_frame(&padded).expect("encrypt padded");
        assert_eq!(decrypt_ipc_frame(&enc_padded).unwrap(), msg);
    }

    #[test]
    fn ipc_frame_decoder_handles_fragmentation_multi_frames_and_cap() {
        let mut dec = IpcFrameDecoder::new();
        let m1 = encode_wire_message(&json!({"type":"update","command":"native-ready","data":null}))
            .unwrap();
        let m2 = encode_wire_message(&json!({"type":"update","command":"callState","data":{"state":"calling"}}))
            .unwrap();
        let mut combined = m1.clone();
        combined.extend_from_slice(&m2);

        // Split right in the middle of frame 1 and frame 2
        let split = m1.len() / 2;
        assert!(dec.push_bytes(&combined[..split]).is_empty());
        let res = dec.push_bytes(&combined[split..]);
        assert_eq!(res.len(), 2);
        assert_eq!(res[0].as_ref().unwrap()["command"], "native-ready");
        assert_eq!(res[1].as_ref().unwrap()["data"]["state"], "calling");

        // Oversized unfinished frame (>4 MiB) is dropped and yields error
        let huge = vec![b'a'; MAX_IPC_FRAME_BYTES + 8];
        let err_res = dec.push_bytes(&huge);
        assert_eq!(err_res.len(), 1);
        assert!(err_res[0].is_err());
        // Buffer cleared so subsequent valid frame still decodes cleanly
        let ok_res = dec.push_bytes(&m1);
        assert_eq!(ok_res.len(), 1);
        assert_eq!(ok_res[0].as_ref().unwrap()["command"], "native-ready");
    }

    #[test]
    fn locate_zalo_call_exe_prefers_portable_then_highest_numeric_version() {
        let root = test_temp_dir("locate");
        let exe_dir = root.join("lvz_bin");
        let lad = root.join("local_app_data");
        let z9 = lad.join("Programs").join("Zalo").join("Zalo-26.9.10").join("plugins").join("capture");
        let z11 = lad.join("Programs").join("Zalo").join("Zalo-26.11.20").join("plugins").join("capture");
        let z12 = lad.join("Programs").join("Zalo").join("Zalo-26.11.12").join("plugins").join("capture");
        fs::create_dir_all(&z9).unwrap();
        fs::create_dir_all(&z11).unwrap();
        fs::create_dir_all(&z12).unwrap();
        fs::write(z9.join("ZaloCall.exe"), b"old").unwrap();
        fs::write(z12.join("ZaloCall.exe"), b"mid").unwrap();
        fs::write(z11.join("ZaloCall.exe"), b"new").unwrap();

        // Numeric tuple comparison must pick 26.11.20 over 26.9.10 (unlike lexicographic)
        let found = locate_zalo_call_exe_in(Some(&exe_dir), Some(&lad)).unwrap();
        assert_eq!(found, z11.join("ZaloCall.exe"));

        // Portable copy beside LVZ.exe wins when present
        let port_dir = exe_dir.join("plugins").join("capture");
        fs::create_dir_all(&port_dir).unwrap();
        fs::write(port_dir.join("ZaloCall.exe"), b"portable").unwrap();
        let found_port = locate_zalo_call_exe_in(Some(&exe_dir), Some(&lad)).unwrap();
        assert_eq!(found_port, port_dir.join("ZaloCall.exe"));
    }

    #[test]
    fn build_make_call_payload_and_init_payload_match_schema() {
        let sess = test_session();
        let dir = PathBuf::from(r"C:\Temp\lvz_data");
        let init = build_init_payload(&sess, &dir, "init");
        assert_eq!(init["type"], "update");
        assert_eq!(init["command"], "init");
        assert_eq!(init["data"]["local"]["id"], "10001");
        assert_eq!(init["data"]["clientVersion"], API_VERSION);
        assert_eq!(init["data"]["language"], "vi");

        let partners = vec![CallPartner {
            id: "20002".to_string(),
            avatar: "avt".to_string(),
            name: "Peer".to_string(),
        }];
        assert_eq!(build_make_call_payload(&partners, false, false, None)["data"]["type"], 1);
        assert_eq!(build_make_call_payload(&partners, false, true, None)["data"]["type"], 3);
        let g = GroupCallInfo {
            id: "999".to_string(),
            name: "Team".to_string(),
            avatar: "ga".to_string(),
            max_users: 8,
        };
        let ga = build_make_call_payload(&partners, true, false, Some(&g));
        assert_eq!(ga["data"]["type"], 5);
        assert_eq!(ga["data"]["groupInfo"]["id"], "999");
        let gv = build_make_call_payload(&partners, true, true, Some(&g));
        assert_eq!(gv["data"]["type"], 6);
    }

    #[test]
    fn build_voicecall_signal_request_maps_all_29_commands_exact_fields() {
        let imei = "imei-xyz";
        let sample_data = json!({
            "calleeId": "u2",
            "callerId": "u1",
            "toId": "u3",
            "uidTo": "u4",
            "partnerId": "u5",
            "userId": "u6",
            "hostCall": "u7",
            "groupId": "g8",
            "callId": 12345,
            "type": 1,
            "typeRequest": 5,
            "callType": 3,
            "codec": "opus",
            "rtcpAddress": "1.2.3.4:1001",
            "rtpAddress": "1.2.3.4:1002",
            "session": "sess-abc",
            "status": 1,
            "extendData": "ext-1",
            "data": "{\"k\":1}",
            "duration": 42,
            "role": 1,
            "isOnCam": true,
            "isOnMic": false,
            "partners": [{"id": "u2"}],
            "joinTime": 1700000,
            "callState": 2,
            "audioState": 1,
            "videoState": 0,
            "srcJoinCall": 1,
            "params": "p"
        });

        let expected_paths = [
            (401, "/api/voicecall/requestcall"),
            (416, "/api/voicecall/request"),
            (407, "/api/voicecall/ringring"),
            (408, "/api/voicecall/answerack"),
            (402, "/api/voicecall/answer"),
            (405, "/api/voicecall/cancel"),
            (406, "/api/voicecall/logendcall"),
            (409, "/api/voicecall/endcall"),
            (411, "/api/voicecall/holdreq"),
            (412, "/api/voicecall/holdresp"),
            (413, "/api/voicecall/unholdreq"),
            (414, "/api/voicecall/unholdresp"),
            (12006, "/api/voicecall/conf"),
            (12056, "/api/voicecall/requestaudio2video"),
            (12064, "/api/voicecall/requestsharescreen"),
            (12433, "/api/voicecall/group/requestcall"),
            (12434, "/api/voicecall/group/request"),
            (12435, "/api/voicecall/group/adduser"),
            (12436, "/api/voicecall/group/answer"),
            (12437, "/api/voicecall/group/cancel"),
            (12438, "/api/voicecall/group/endcall"),
            (12439, "/api/voicecall/group/ringring"),
            (12445, "/api/voicecall/group/state"),
            (12446, "/api/voicecall/group/finish"),
            (12447, "/api/voicecall/group/notify"),
            (12097, "/api/voicecall/group/ping"),
            (12098, "/api/voicecall/group/broadcast"),
            (12043, "/api/voicecall/group/join"),
            (12044, "/api/voicecall/group/sharescreen"),
        ];

        for (cmd, expected_path) in expected_paths {
            let (path, payload) = build_voicecall_signal_request(cmd, &sample_data, imei).unwrap();
            assert_eq!(path, expected_path, "cmd={cmd}");
            match cmd {
                402 => {
                    assert_eq!(payload["session_id"], "sess-abc");
                    assert!(payload.get("session").is_none());
                    assert_eq!(payload["subCommand"], 3);
                    assert_eq!(payload["extendData"], "ext-1");
                }
                405 => assert_eq!(payload["callerId"], "u3"),
                406 => {
                    assert_eq!(payload["call_id"], 12345);
                    assert_eq!(payload["partner_id"], "u5");
                    assert_eq!(payload["logdata"], "{\"k\":1}");
                }
                12097 | 12098 | 12043 | 12044 => {
                    assert!(payload.get("audiostate").is_some(), "cmd={cmd}");
                    assert!(payload.get("videostate").is_some(), "cmd={cmd}");
                    assert!(payload.get("audioState").is_none(), "cmd={cmd}");
                }
                _ => {}
            }
        }
        assert!(build_voicecall_signal_request(99999, &sample_data, imei).is_err());
    }

    #[test]
    fn prepare_voip_control_payload_filters_stale_and_attaches_incall_status() {
        let now = 1_750_000_000_000i64;
        let fresh = json!({
            "act": "request",
            "act_type": "voip",
            "data": format!(r#"{{"callId":1,"ts":{}}}"#, now - 5_000),
        });
        let p_free = prepare_voip_control_payload(&fresh, false, now).unwrap();
        assert_eq!(p_free["type"], "control");
        assert_eq!(p_free["data"]["inCallStatus"], Value::Null);
        assert_eq!(p_free["data"]["data"]["callId"], 1);

        let p_busy = prepare_voip_control_payload(&fresh, true, now).unwrap();
        assert_eq!(p_busy["data"]["inCallStatus"], "zalo");

        let stale = json!({
            "act": "request",
            "act_type": "voip",
            "data": { "callId": 1, "ts": now - 61_000 },
        });
        assert!(prepare_voip_control_payload(&stale, false, now).is_none());
    }

    #[test]
    fn active_call_tracker_emits_409_405_402_and_deduplicates() {
        // 1. 1-1 outgoing connected: 401 (callId=0) -> recvSignal(401) (callId=987654) -> 416 -> 408 => 409
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        assert!(t.is_active());
        t.on_send_signal(401, &json!({"calleeId": "20002", "callId": 0, "type": 1}));
        t.on_recv_signal(401, &json!({"callId": 987654}));
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 987654}));
        t.on_send_signal(408, &json!({"calleeId": "20002", "callId": 987654}));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 409");
        assert_eq!(cmd, 409);
        let (path, payload) = build_voicecall_signal_request(cmd, &data, "imei-1").unwrap();
        assert_eq!(path, "/api/voicecall/endcall");
        assert_eq!(payload["uidTo"], "20002");
        assert_eq!(payload["callId"], 987654);
        assert_eq!(payload["status"], 3);
        assert!(t.take_hangup_signal(true).is_none(), "must deduplicate second call");

        // 2a. 1-1 outgoing ringing audio -> 405 with callType=0
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        t.on_send_signal(401, &json!({"calleeId": "20002", "callId": 0, "type": 1}));
        t.on_recv_signal(401, &json!({"callId": 111222}));
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 111222}));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 405 audio");
        assert_eq!(cmd, 405);
        let (path, payload) = build_voicecall_signal_request(cmd, &data, "imei-1").unwrap();
        assert_eq!(path, "/api/voicecall/cancel");
        assert_eq!(payload["callerId"], "20002");
        assert_eq!(payload["callId"], 111222);
        assert_eq!(payload["callType"], 0);

        // 2b. 1-1 outgoing ringing video -> 405 with callType=1
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, true, "10001");
        t.on_send_signal(401, &json!({"calleeId": "20002", "callId": 0, "type": 3}));
        t.on_recv_signal(401, &json!({"callId": 333444}));
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 333444}));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 405 video");
        assert_eq!(cmd, 405);
        let (_, payload) = build_voicecall_signal_request(cmd, &data, "imei-1").unwrap();
        assert_eq!(payload["callType"], 1);

        // 3. 1-1 incoming ringing -> 402 with status=3 (reject)
        let mut t = ActiveCallTracker::default();
        t.on_incoming_voip_control(&json!({
            "type": "control",
            "data": {
                "act": "request",
                "act_type": "voip",
                "data": { "callId": 555666, "uidN": "30003", "callType": 1 }
            }
        }));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 402 reject");
        assert_eq!(cmd, 402);
        let (path, payload) = build_voicecall_signal_request(cmd, &data, "imei-1").unwrap();
        assert_eq!(path, "/api/voicecall/answer");
        assert_eq!(payload["callerId"], "30003");
        assert_eq!(payload["callId"], 555666);
        assert_eq!(payload["status"], 3);

        // 4. 1-1 incoming accepted (402 status=0) -> 409
        let mut t = ActiveCallTracker::default();
        t.on_incoming_voip_control(&json!({
            "type": "control",
            "data": {
                "act": "request",
                "act_type": "voip",
                "data": { "callId": 777888, "callerId": "40004", "callType": 3 }
            }
        }));
        t.on_send_signal(402, &json!({"callerId": "40004", "callId": 777888, "status": 0}));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 409 after accept");
        assert_eq!(cmd, 409);
        assert_eq!(data["callId"], 777888);

        // 5. Deduplication when ZaloCall already sent 409 or 405
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 999000}));
        t.on_send_signal(405, &json!({"toId": "20002", "callId": 999000}));
        assert!(t.take_hangup_signal(true).is_none());

        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 999001}));
        t.on_send_signal(408, &json!({"calleeId": "20002", "callId": 999001}));
        t.on_send_signal(409, &json!({"toId": "20002", "callId": 999001}));
        assert!(t.take_hangup_signal(true).is_none());

        // 6. Deduplication when remote WS endcall/cancel arrived
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        t.on_send_signal(416, &json!({"calleeId": "20002", "callId": 121212}));
        t.on_incoming_voip_control(&json!({
            "type": "control",
            "data": { "act": "endcall", "act_type": "voip", "data": { "callId": "121212" } }
        }));
        assert!(t.take_hangup_signal(true).is_none());

        // 7. Group dialing -> 12437; group connected -> None if ZaloCall handles it, 12438 otherwise
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("888999", true, true, "10001");
        t.on_send_signal(12433, &json!({"groupId": "888999", "callId": 0, "typeRequest": 6, "partners": [{"id": "u2"}]}));
        t.on_recv_signal(12433, &json!({"callId": 454545}));
        t.on_send_signal(12434, &json!({"groupId": "888999", "callId": 454545, "callType": 6, "partners": [{"id": "u2"}]}));
        let (cmd, data) = t.take_hangup_signal(true).expect("expected 12437 group cancel");
        assert_eq!(cmd, 12437);
        assert_eq!(data["callId"], 454545);

        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("888999", true, false, "10001");
        t.on_send_signal(12434, &json!({"groupId": "888999", "callId": 565656, "callType": 5, "partners": [{"id": "u2"}]}));
        t.on_incoming_voip_control(&json!({
            "type": "control",
            "data": { "act": "group_answer", "act_type": "voip", "data": { "callId": 565656 } }
        }));
        assert!(
            t.take_hangup_signal(true).is_none(),
            "connected group call delegates 12438 to ZaloCall when running"
        );
        let (cmd, data) = t
            .take_hangup_signal(false)
            .expect("expected 12438 when shutting down / ZaloCall dead");
        assert_eq!(cmd, 12438);
        assert_eq!(data["callId"], 565656);
    }

    #[ignore = "Launches real local ZaloCall.exe without placing any real call"]
    #[test]
    fn live_smoke_zalo_call_handshake() {
        let exe = locate_zalo_call_exe().expect("ZaloCall.exe must be installed to run live smoke");
        eprintln!("[SMOKE] Found ZaloCall.exe at {}", exe.display());

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let mut bridge = CallBridge::new(ev_tx);
            let sess = test_session();
            let tmp = test_temp_dir("live_smoke");
            fs::create_dir_all(&tmp).unwrap();
            bridge.set_init_payload(build_init_payload(&sess, &tmp, "init"));

            bridge
                .send_and_start(json!({
                    "type": "request",
                    "command": "listDevice",
                    "data": null,
                }))
                .expect("send_and_start listDevice");

            let mut got_ready = false;
            let mut got_devices = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
            while !(got_ready && got_devices) {
                let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remain.is_zero() {
                    break;
                }
                match tokio::time::timeout(remain, ev_rx.recv()).await {
                    Ok(Some(CallBridgeEvent::NativeReady)) => {
                        eprintln!("[SMOKE] NativeReady received");
                        got_ready = true;
                    }
                    Ok(Some(CallBridgeEvent::DeviceListReceived(dev))) => {
                        eprintln!("[SMOKE] DeviceListReceived: {dev}");
                        got_devices = true;
                    }
                    Ok(Some(CallBridgeEvent::Log(l))) => eprintln!("{l}"),
                    Ok(Some(CallBridgeEvent::Exited { reason })) => {
                        panic!("ZaloCall exited prematurely: {reason}");
                    }
                    Ok(Some(other)) => eprintln!("[SMOKE] Event: {other:?}"),
                    Ok(None) => break,
                    Err(_) => break,
                }
            }

            bridge.shutdown();
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(got_ready, "expected NativeReady from real ZaloCall.exe");
            assert!(got_devices, "expected DeviceListReceived from real ZaloCall.exe");
        });
    }

    #[test]
    fn active_call_tracker_guards_call_waiting_resets_flags_and_rejects_incoming_group() {
        // 1. Call-waiting 402 busy-reject for Call B must NOT overwrite active 1-1 Call A.
        let mut t = ActiveCallTracker::default();
        t.on_outgoing_start("20002", false, false, "10001");
        t.on_send_signal(401, &json!({"calleeId": "20002", "callId": 0, "type": 1}));
        t.on_recv_signal(401, &json!({"callId": 111222}));
        t.on_send_signal(408, &json!({"calleeId": "20002", "callId": 111222}));
        // Incoming Call B arrives while Call A is active -> ignored by tracker.
        t.on_incoming_voip_control(&json!({
            "type": "control",
            "data": { "act": "request", "act_type": "voip", "data": { "callId": 999888, "callerId": "30003", "callType": 1 } }
        }));
        // ZaloCall busy-rejects Call B with 402 status=1 -> must NOT clobber Call A.
        t.on_send_signal(402, &json!({"callerId": "30003", "callId": 999888, "status": 1}));
        let (cmd, data) = t.take_hangup_signal(true).expect("Call A hangup must stay intact");
        assert_eq!(cmd, 409);
        assert_eq!(data["callId"], 111222);
        assert_eq!(data["toId"], "20002");

        // 2. Call-waiting 402 while active Group Call A also leaves Group Call A intact.
        let mut g = ActiveCallTracker::default();
        g.on_outgoing_start("888999", true, false, "10001");
        g.on_send_signal(12433, &json!({"groupId": "888999", "callId": 0, "typeRequest": 5, "partners": [{"id": "u2"}]}));
        g.on_recv_signal(12433, &json!({"callId": 777111}));
        g.on_send_signal(402, &json!({"callerId": "30003", "callId": 999888, "status": 3}));
        let (gcmd, gdata) = g.take_hangup_signal(true).expect("Group Call A cancel must stay intact");
        assert_eq!(gcmd, 12437);
        assert_eq!(gdata["callId"], 777111);

        // 3. New call 401/416 and 12433/12434 reset connected, remote_ended, and hangup_signal_sent.
        let mut r = ActiveCallTracker::default();
        r.on_outgoing_start("20002", false, false, "10001");
        r.on_send_signal(416, &json!({"calleeId": "20002", "callId": 1001}));
        r.on_send_signal(408, &json!({"calleeId": "20002", "callId": 1001}));
        r.on_send_signal(409, &json!({"toId": "20002", "callId": 1001}));
        // New call starts before callState:"free" clears tracker.
        r.on_send_signal(401, &json!({"calleeId": "50005", "callId": 0, "type": 3}));
        r.on_recv_signal(401, &json!({"callId": 2002}));
        let (ncmd, ndata) = r.take_hangup_signal(true).expect("new call must emit 405 video cancel");
        assert_eq!(ncmd, 405);
        assert_eq!(ndata["callId"], 2002);
        assert_eq!(ndata["toId"], "50005");
        assert_eq!(ndata["callType"], 1);

        // 4. Incoming request / group_request accepted when previous call has remote_ended == true.
        let mut e = ActiveCallTracker::default();
        e.on_outgoing_start("20002", false, false, "10001");
        e.on_send_signal(416, &json!({"calleeId": "20002", "callId": 3003}));
        e.on_incoming_voip_control(&json!({
            "type": "control",
            "data": { "act": "endcall", "act_type": "voip", "data": { "callId": 3003 } }
        }));
        assert!(e.take_hangup_signal(true).is_none());
        e.on_incoming_voip_control(&json!({
            "type": "control",
            "data": {
                "act": "group_request",
                "act_type": "voip",
                "data": { "callId": 4004, "hostCall": "60006", "groupId": "777", "callType": 5, "partners": [{"id": "60006"}] }
            }
        }));
        // 5. Incoming ringing group call (!is_caller && is_group) emits 12438 reject/endcall.
        let (ig_cmd, ig_data) = e
            .take_hangup_signal(true)
            .expect("incoming ringing group call must emit 12438");
        assert_eq!(ig_cmd, 12438);
        assert_eq!(ig_data["callId"], 4004);
        assert_eq!(ig_data["hostCall"], "60006");
        assert!(e.take_hangup_signal(true).is_none(), "must deduplicate");
    }

    #[test]
    fn call_bridge_shutdown_async_drains_end_call_and_terminates_child() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let mut bridge = CallBridge::new(ev_tx);

            let seq = NEXT_SPAWN_SEQ.fetch_add(1, AtomicOrdering::AcqRel);
            let pid = std::process::id();
            let recv_pipe = format!(r"\\.\pipe\PipeLVZTestRecv_{pid}_{seq}");
            let send_pipe = format!(r"\\.\pipe\PipeLVZTestSend_{pid}_{seq}");

            let recv_server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&recv_pipe)
                .unwrap();
            let send_server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(&send_pipe)
                .unwrap();

            let mut cmd = tokio::process::Command::new("sort.exe");
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let child = cmd.spawn().expect("spawn sort.exe");
            let job = CallJobObject::new_kill_on_close().expect("CallJobObject");
            job.assign_process_raw(child.raw_handle().unwrap()).unwrap();

            let (out_tx, out_rx) = mpsc::unbounded_channel();
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let task = tokio::spawn(run_call_session(
                child,
                Some(job),
                recv_server,
                send_server,
                None,
                out_rx,
                shutdown_rx,
                bridge.ev_tx.clone(),
            ));
            bridge.active = Some(ActiveCallSession {
                out_tx,
                shutdown_tx: Some(shutdown_tx),
                task,
            });

            // Connect simulated ZaloCall.exe pipe clients.
            let mut client_send_to_lvz = ClientOptions::new().open(&recv_pipe).unwrap();
            let mut client_recv_from_lvz = ClientOptions::new().open(&send_pipe).unwrap();

            let ready_wire = encode_wire_message(&json!({
                "type": "update",
                "command": "native-ready",
                "data": null
            }))
            .unwrap();
            client_send_to_lvz.write_all(&ready_wire).await.unwrap();
            client_send_to_lvz.flush().await.unwrap();

            // Wait until NativeReady arrives so native_ready == true in run_call_session.
            let got_ready = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(ev) = ev_rx.recv().await {
                    if matches!(ev, CallBridgeEvent::NativeReady) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            assert!(got_ready, "expected NativeReady");

            // Enqueue endCall immediately followed by shutdown_async (no sleep in between).
            assert!(bridge.send_if_running(json!({
                "type": "request",
                "command": "endCall",
                "data": null
            })));
            let reader_handle = tokio::spawn(async move {
                let mut dec = IpcFrameDecoder::new();
                let mut buf = [0u8; 4096];
                let mut frames = Vec::new();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                while tokio::time::Instant::now() < deadline {
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout(rem, client_recv_from_lvz.read(&mut buf)).await {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            for v in dec.push_bytes(&buf[..n]).into_iter().flatten() {
                                frames.push(v);
                            }
                            if frames.iter().any(|f| f["command"] == "endCall") {
                                break;
                            }
                        }
                        Ok(Err(_)) => break,
                    }
                }
                frames
            });

            bridge.shutdown_async().await;
            let frames = reader_handle.await.unwrap();
            assert!(
                frames.iter().any(|f| f["command"] == "endCall"),
                "expected drained endCall frame on pipe, got: {frames:?}"
            );

            let mut got_exited = false;
            while let Ok(ev) = ev_rx.try_recv() {
                if matches!(ev, CallBridgeEvent::Exited { .. }) {
                    got_exited = true;
                }
            }
            assert!(got_exited, "expected CallBridgeEvent::Exited after shutdown_async");
        });
    }
}
