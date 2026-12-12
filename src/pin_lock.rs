//! Local 5-digit PIN lock core:
//! - Windows CNG PBKDF2-HMAC-SHA256 (`#[link(name = "bcrypt")]`) with RAII handle cleanup
//! - Win32 DPAPI sealed envelope (`crate::win_native::{dpapi_protect, dpapi_unprotect}`)
//! - Persistent anti-brute-force rate limiting with clock-skew protection

use crate::win_native::{dpapi_protect, dpapi_unprotect};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::Path;
use std::ptr;

#[allow(dead_code)]
pub const AUTO_LOCK_PRESET_SECS: &[u32] = &[30, 60, 120, 300, 600, 900, 1800, 3600, 0];

#[allow(dead_code)]
pub const DEFAULT_AUTO_LOCK_SECS: u32 = 300;

#[allow(dead_code)]
pub const PBKDF2_ITERATIONS: u64 = 200_000;

const PIN_RECORD_VERSION: u32 = 1;
const CONV_PINS_FILE_NAME: &str = "conv_pins.dat";
const PIN_DIGIT_LEN: usize = 5;
const SALT_LEN_BYTES: usize = 16;
const HASH_LEN_BYTES: usize = 32;
const MAX_COOLDOWN_SECS: u32 = 300;
const MAX_COOLDOWN_MS: i64 = (MAX_COOLDOWN_SECS as i64) * 1_000;
const MAX_PBKDF2_ITERATIONS: u64 = 5_000_000;

const BCRYPT_SHA256_ALGORITHM: &[u16] = &[
    b'S' as u16, b'H' as u16, b'A' as u16, b'2' as u16, b'5' as u16, b'6' as u16, 0,
];
const BCRYPT_ALG_HANDLE_HMAC_FLAG: u32 = 0x0000_0008;

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptOpenAlgorithmProvider(
        ph_algorithm: *mut *mut c_void,
        psz_alg_id: *const u16,
        psz_implementation: *const u16,
        dw_flags: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(h_algorithm: *mut c_void, dw_flags: u32) -> i32;
    fn BCryptDeriveKeyPBKDF2(
        h_prf: *mut c_void,
        pb_password: *const u8,
        cb_password: u32,
        pb_salt: *const u8,
        cb_salt: u32,
        c_iterations: u64,
        pb_derived_key: *mut u8,
        cb_derived_key: u32,
        dw_flags: u32,
    ) -> i32;
}

struct CngHmacSha256Provider {
    alg_handle: *mut c_void,
}

impl Drop for CngHmacSha256Provider {
    fn drop(&mut self) {
        if !self.alg_handle.is_null() {
            unsafe {
                let _ = BCryptCloseAlgorithmProvider(self.alg_handle, 0);
            }
            self.alg_handle = ptr::null_mut();
        }
    }
}

impl CngHmacSha256Provider {
    fn open() -> Result<Self, String> {
        let mut alg_handle: *mut c_void = ptr::null_mut();
        let status = unsafe {
            BCryptOpenAlgorithmProvider(
                &mut alg_handle,
                BCRYPT_SHA256_ALGORITHM.as_ptr(),
                ptr::null(),
                BCRYPT_ALG_HANDLE_HMAC_FLAG,
            )
        };
        if status < 0 || alg_handle.is_null() {
            if !alg_handle.is_null() {
                unsafe {
                    let _ = BCryptCloseAlgorithmProvider(alg_handle, 0);
                }
            }
            return Err(format!(
                "BCryptOpenAlgorithmProvider(SHA256-HMAC) lỗi: 0x{status:08x}"
            ));
        }
        Ok(Self { alg_handle })
    }

    fn derive_pbkdf2(
        &self,
        password: &[u8],
        salt: &[u8],
        iterations: u64,
        out: &mut [u8],
    ) -> Result<(), String> {
        if iterations == 0 || iterations > MAX_PBKDF2_ITERATIONS {
            return Err(format!(
                "Số vòng lặp PBKDF2 không hợp lệ: {iterations} (cho phép 1..={MAX_PBKDF2_ITERATIONS})."
            ));
        }
        if out.is_empty() {
            return Err("Độ dài khóa dẫn xuất PBKDF2 không được bằng 0.".to_string());
        }
        let cb_password = u32::try_from(password.len())
            .map_err(|_| "Độ dài mã PIN vượt quá giới hạn u32.".to_string())?;
        let cb_salt = u32::try_from(salt.len())
            .map_err(|_| "Độ dài salt vượt quá giới hạn u32.".to_string())?;
        let cb_derived = u32::try_from(out.len())
            .map_err(|_| "Độ dài khóa dẫn xuất vượt quá giới hạn u32.".to_string())?;

        let pb_password = if password.is_empty() {
            ptr::null()
        } else {
            password.as_ptr()
        };
        let pb_salt = if salt.is_empty() {
            ptr::null()
        } else {
            salt.as_ptr()
        };

        let status = unsafe {
            BCryptDeriveKeyPBKDF2(
                self.alg_handle,
                pb_password,
                cb_password,
                pb_salt,
                cb_salt,
                iterations,
                out.as_mut_ptr(),
                cb_derived,
                0,
            )
        };
        if status < 0 {
            return Err(format!("BCryptDeriveKeyPBKDF2 lỗi: 0x{status:08x}"));
        }
        Ok(())
    }
}

fn pbkdf2_hmac_sha256(
    password: &[u8],
    salt: &[u8],
    iterations: u64,
) -> Result<[u8; HASH_LEN_BYTES], String> {
    let provider = CngHmacSha256Provider::open()?;
    let mut derived = [0u8; HASH_LEN_BYTES];
    provider.derive_pbkdf2(password, salt, iterations, &mut derived)?;
    Ok(derived)
}

#[allow(dead_code)]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, aligned mutable reference to a `u8` inside `buf`.
        unsafe { ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

#[allow(dead_code)]
pub fn format_timeout_label(secs: u32) -> &'static str {
    let preset_secs = AUTO_LOCK_PRESET_SECS[preset_index_for_secs(secs)];
    match preset_secs {
        30 => "30 giây",
        60 => "1 phút",
        120 => "2 phút",
        300 => "5 phút",
        600 => "10 phút",
        900 => "15 phút",
        1800 => "30 phút",
        3600 => "60 phút",
        0 => "Không tự khóa",
        _ => "5 phút",
    }
}

#[allow(dead_code)]
pub fn preset_index_for_secs(secs: u32) -> usize {
    if let Some(exact_idx) = AUTO_LOCK_PRESET_SECS.iter().position(|&v| v == secs) {
        return exact_idx;
    }
    let default_idx = AUTO_LOCK_PRESET_SECS
        .iter()
        .position(|&v| v == DEFAULT_AUTO_LOCK_SECS)
        .unwrap_or(0);
    // `0` represents "Không tự khóa" (never auto-lock), not a 0-second timeout;
    // exclude it from nearest-duration matching so small positive timeouts snap to `30s`.
    AUTO_LOCK_PRESET_SECS
        .iter()
        .enumerate()
        .filter(|(_, &v)| v > 0)
        .min_by_key(|(_, &v)| v.abs_diff(secs))
        .map(|(idx, _)| idx)
        .unwrap_or(default_idx)
}

#[allow(dead_code)]
pub fn validate_5_digit_pin(pin: &str) -> Result<(), String> {
    if pin.len() != PIN_DIGIT_LEN || !pin.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Mã PIN phải gồm đúng 5 chữ số (0–9).".to_string());
    }
    Ok(())
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinStoredRecord {
    pub version: u32,
    pub enabled: bool,
    pub salt_b64: String,
    pub hash_b64: String,
    pub iterations: u64,
    pub auto_lock_secs: u32,
    pub failed_attempts: u32,
    pub cooldown_until_ms: i64,
    pub locked: bool,
    pub locked_uid: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinStatusSnapshot {
    pub has_pin: bool,
    pub enabled: bool,
    pub locked: bool,
    pub auto_lock_secs: u32,
    pub failed_attempts: u32,
    pub cooldown_remaining_secs: u32,
    pub recovery_qr_active: bool,
    pub locked_uid: String,
    pub recovery_error: Option<String>,
}

#[allow(dead_code)]
pub fn protect_pin_record_b64(rec: &PinStoredRecord) -> Result<String, String> {
    let mut json_bytes =
        serde_json::to_vec(rec).map_err(|e| format!("Tuần tự hóa bản ghi PIN thất bại: {e}"))?;
    let protected_res = dpapi_protect(&json_bytes);
    zeroize_bytes(&mut json_bytes);
    let protected =
        protected_res.map_err(|e| format!("Mã hóa DPAPI bản ghi PIN thất bại: {e}"))?;
    Ok(B64.encode(protected))
}

#[allow(dead_code)]
pub fn unprotect_pin_record_b64(raw: &str) -> Result<Option<PinStoredRecord>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let blob = B64
        .decode(trimmed)
        .map_err(|e| format!("Giải mã Base64 bản ghi PIN thất bại: {e}"))?;
    let mut plain = dpapi_unprotect(&blob)
        .map_err(|e| format!("Giải mã DPAPI bản ghi PIN thất bại: {e}"))?;
    let parsed_res = serde_json::from_slice::<PinStoredRecord>(&plain);
    zeroize_bytes(&mut plain);
    let rec = parsed_res.map_err(|e| format!("Phân tích JSON bản ghi PIN thất bại: {e}"))?;
    if rec.version != PIN_RECORD_VERSION {
        return Err(format!(
            "Phiên bản bản ghi PIN không được hỗ trợ: {}.",
            rec.version
        ));
    }
    Ok(Some(rec))
}

fn derive_salted_pin_hash(new_pin: &str) -> Result<(String, String), String> {
    validate_5_digit_pin(new_pin)?;
    let mut salt = [0u8; SALT_LEN_BYTES];
    OsRng
        .try_fill_bytes(&mut salt)
        .map_err(|e| format!("Không thể sinh salt ngẫu nhiên từ hệ điều hành: {e}"))?;
    let mut hash = pbkdf2_hmac_sha256(new_pin.as_bytes(), &salt, PBKDF2_ITERATIONS)?;
    let salt_b64 = B64.encode(salt);
    let hash_b64 = B64.encode(hash);
    zeroize_bytes(&mut salt);
    zeroize_bytes(&mut hash);
    Ok((salt_b64, hash_b64))
}

fn verify_salted_pin_digest(
    salt_b64: &str,
    hash_b64: &str,
    iterations: u64,
    candidate: &str,
) -> Result<bool, String> {
    validate_5_digit_pin(candidate)?;

    let salt = B64
        .decode(salt_b64.trim())
        .map_err(|e| format!("Salt PIN Base64 không hợp lệ: {e}"))?;
    if salt.is_empty() {
        return Err("Salt PIN không được rỗng.".to_string());
    }
    let mut stored_hash = B64
        .decode(hash_b64.trim())
        .map_err(|e| format!("Hash PIN Base64 không hợp lệ: {e}"))?;
    if stored_hash.len() != HASH_LEN_BYTES {
        zeroize_bytes(&mut stored_hash);
        return Err("Độ dài hash PIN lưu trữ không hợp lệ.".to_string());
    }

    let mut derived = pbkdf2_hmac_sha256(candidate.as_bytes(), &salt, iterations)?;
    let matched = constant_time_eq(&derived, &stored_hash);
    zeroize_bytes(&mut derived);
    zeroize_bytes(&mut stored_hash);
    Ok(matched)
}

#[allow(dead_code)]
pub fn setup_or_change_pin(
    new_pin: &str,
    auto_lock_secs: u32,
    locked_uid: String,
) -> Result<PinStoredRecord, String> {
    let (salt_b64, hash_b64) = derive_salted_pin_hash(new_pin)?;

    Ok(PinStoredRecord {
        version: PIN_RECORD_VERSION,
        enabled: true,
        salt_b64,
        hash_b64,
        iterations: PBKDF2_ITERATIONS,
        auto_lock_secs,
        failed_attempts: 0,
        cooldown_until_ms: 0,
        locked: false,
        locked_uid,
    })
}

fn cooldown_secs_for_attempts(failed_attempts: u32) -> u32 {
    match failed_attempts {
        0..=3 => 0,
        4 => 15,
        5 => 30,
        6 => 60,
        7 => 120,
        _ => MAX_COOLDOWN_SECS,
    }
}

fn cooldown_secs_until(cooldown_until_ms: i64, now_wall_ms: i64) -> u32 {
    if cooldown_until_ms <= 0 || now_wall_ms >= cooldown_until_ms {
        return 0;
    }
    let delta_ms = i128::from(cooldown_until_ms) - i128::from(now_wall_ms);
    if delta_ms <= 0 {
        return 0;
    }
    let secs = (delta_ms as u128).div_ceil(1_000);
    secs.min(u128::from(MAX_COOLDOWN_SECS)) as u32
}

#[allow(dead_code)]
pub fn remaining_cooldown_secs(rec: &PinStoredRecord, now_wall_ms: i64) -> u32 {
    cooldown_secs_until(rec.cooldown_until_ms, now_wall_ms)
}

#[allow(dead_code)]
pub fn verify_pin_attempt(
    rec: &mut PinStoredRecord,
    candidate: &str,
    now_wall_ms: i64,
) -> Result<bool, String> {
    if !rec.enabled {
        return Err("Khóa PIN hiện chưa được bật.".to_string());
    }
    if rec.version != PIN_RECORD_VERSION {
        return Err(format!(
            "Phiên bản bản ghi PIN không được hỗ trợ: {}.",
            rec.version
        ));
    }

    let remain = remaining_cooldown_secs(rec, now_wall_ms);
    if remain > 0 {
        // Heal backward clock skew so persisted cooldown never exceeds MAX_COOLDOWN_SECS from `now_wall_ms`.
        let max_until = now_wall_ms.saturating_add(MAX_COOLDOWN_MS);
        if rec.cooldown_until_ms > max_until {
            rec.cooldown_until_ms = max_until;
        }
        return Err(format!(
            "Bạn đã nhập sai PIN quá nhiều lần. Vui lòng thử lại sau {remain} giây."
        ));
    }

    let matched = verify_salted_pin_digest(&rec.salt_b64, &rec.hash_b64, rec.iterations, candidate)?;

    if matched {
        rec.failed_attempts = 0;
        rec.cooldown_until_ms = 0;
        rec.locked = false;
        Ok(true)
    } else {
        rec.failed_attempts = rec.failed_attempts.saturating_add(1);
        let penalty_secs = cooldown_secs_for_attempts(rec.failed_attempts);
        rec.cooldown_until_ms = if penalty_secs == 0 {
            0
        } else {
            now_wall_ms.saturating_add(i64::from(penalty_secs) * 1_000)
        };
        Ok(false)
    }
}

fn default_true() -> bool {
    true
}

/// Per-conversation 5-digit PIN entry (hashed with 200k PBKDF2-HMAC-SHA256 iterations).
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvPinEntry {
    pub salt_b64: String,
    pub hash_b64: String,
    pub iterations: u64,
    pub failed_attempts: u32,
    pub cooldown_until_ms: i64,
    #[serde(default = "default_true")]
    pub auto_relock_on_switch: bool,
}

/// Persistent Win32 DPAPI-sealed store mapping `conv_id -> ConvPinEntry`.
#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvPinStore {
    pub version: u32,
    pub entries: BTreeMap<String, ConvPinEntry>,
    #[serde(skip)]
    pub load_error: Option<String>,
}

impl Default for ConvPinStore {
    fn default() -> Self {
        Self {
            version: PIN_RECORD_VERSION,
            entries: BTreeMap::new(),
            load_error: None,
        }
    }
}

#[allow(dead_code)]
impl ConvPinStore {
    pub fn has_pin(&self, conv_id: &str) -> bool {
        let cid = conv_id.trim();
        !cid.is_empty() && self.entries.contains_key(cid)
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn protected_conv_ids(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn auto_relock_on_switch(&self, conv_id: &str) -> bool {
        let cid = conv_id.trim();
        self.entries
            .get(cid)
            .map(|e| e.auto_relock_on_switch)
            .unwrap_or(true)
    }

    pub fn set_auto_relock_on_switch(&mut self, conv_id: &str, enabled: bool) -> bool {
        let cid = conv_id.trim();
        if let Some(entry) = self.entries.get_mut(cid) {
            entry.auto_relock_on_switch = enabled;
            true
        } else {
            false
        }
    }

    pub fn remaining_cooldown_secs(&self, conv_id: &str, now_wall_ms: i64) -> u32 {
        let cid = conv_id.trim();
        self.entries
            .get(cid)
            .map(|e| cooldown_secs_until(e.cooldown_until_ms, now_wall_ms))
            .unwrap_or(0)
    }

    pub fn setup_pin(
        &mut self,
        conv_id: &str,
        new_pin: &str,
        auto_relock_on_switch: bool,
    ) -> Result<(), String> {
        let cid = conv_id.trim();
        if cid.is_empty() {
            return Err("ID cuộc trò chuyện không hợp lệ.".to_string());
        }
        let (salt_b64, hash_b64) = derive_salted_pin_hash(new_pin)?;
        self.entries.insert(
            cid.to_string(),
            ConvPinEntry {
                salt_b64,
                hash_b64,
                iterations: PBKDF2_ITERATIONS,
                failed_attempts: 0,
                cooldown_until_ms: 0,
                auto_relock_on_switch,
            },
        );
        self.load_error = None;
        Ok(())
    }

    pub fn verify_pin(
        &mut self,
        conv_id: &str,
        candidate: &str,
        now_wall_ms: i64,
    ) -> Result<bool, String> {
        let cid = conv_id.trim();
        let entry = self
            .entries
            .get_mut(cid)
            .ok_or_else(|| "Cuộc trò chuyện này chưa cài mã PIN.".to_string())?;

        let remain = cooldown_secs_until(entry.cooldown_until_ms, now_wall_ms);
        if remain > 0 {
            let max_until = now_wall_ms.saturating_add(MAX_COOLDOWN_MS);
            if entry.cooldown_until_ms > max_until {
                entry.cooldown_until_ms = max_until;
            }
            return Err(format!(
                "Bạn đã nhập sai PIN quá nhiều lần. Vui lòng thử lại sau {remain} giây."
            ));
        }

        let matched =
            verify_salted_pin_digest(&entry.salt_b64, &entry.hash_b64, entry.iterations, candidate)?;

        if matched {
            entry.failed_attempts = 0;
            entry.cooldown_until_ms = 0;
            Ok(true)
        } else {
            entry.failed_attempts = entry.failed_attempts.saturating_add(1);
            let penalty_secs = cooldown_secs_for_attempts(entry.failed_attempts);
            entry.cooldown_until_ms = if penalty_secs == 0 {
                0
            } else {
                now_wall_ms.saturating_add(i64::from(penalty_secs) * 1_000)
            };
            Ok(false)
        }
    }

    pub fn change_pin(
        &mut self,
        conv_id: &str,
        current_pin: &str,
        new_pin: &str,
        now_wall_ms: i64,
    ) -> Result<(), String> {
        if !self.verify_pin(conv_id, current_pin, now_wall_ms)? {
            return Err("Mã PIN hiện tại của cuộc trò chuyện không đúng.".to_string());
        }
        let cid = conv_id.trim();
        let auto_relock = self.auto_relock_on_switch(cid);
        self.setup_pin(cid, new_pin, auto_relock)
    }

    pub fn remove_pin(
        &mut self,
        conv_id: &str,
        current_pin: &str,
        now_wall_ms: i64,
    ) -> Result<(), String> {
        if !self.verify_pin(conv_id, current_pin, now_wall_ms)? {
            return Err("Mã PIN hiện tại của cuộc trò chuyện không đúng.".to_string());
        }
        let cid = conv_id.trim();
        self.entries.remove(cid);
        Ok(())
    }

    pub fn force_remove_pin(&mut self, conv_id: &str) -> bool {
        let cid = conv_id.trim();
        self.entries.remove(cid).is_some()
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let path = dir.join(CONV_PINS_FILE_NAME);
        let raw = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                return Self {
                    load_error: Some(format!("Không đọc được dữ liệu PIN hội thoại: {e}")),
                    ..Self::default()
                };
            }
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let blob = match B64.decode(trimmed) {
            Ok(b) => b,
            Err(e) => {
                return Self {
                    load_error: Some(format!("Giải mã Base64 PIN hội thoại lỗi: {e}")),
                    ..Self::default()
                };
            }
        };
        let mut plain = match dpapi_unprotect(&blob) {
            Ok(p) => p,
            Err(e) => {
                return Self {
                    load_error: Some(format!("Giải mã DPAPI PIN hội thoại lỗi: {e}")),
                    ..Self::default()
                };
            }
        };
        let parsed = serde_json::from_slice::<Self>(&plain);
        zeroize_bytes(&mut plain);
        match parsed {
            Ok(mut store) => {
                if store.version != PIN_RECORD_VERSION {
                    return Self {
                        load_error: Some(format!(
                            "Phiên bản dữ liệu PIN hội thoại không hỗ trợ: {}.",
                            store.version
                        )),
                        ..Self::default()
                    };
                }
                store.load_error = None;
                store
            }
            Err(e) => Self {
                load_error: Some(format!("Phân tích JSON PIN hội thoại lỗi: {e}")),
                ..Self::default()
            },
        }
    }

    pub fn save_to_dir(&self, dir: &Path) -> Result<(), String> {
        let mut json_bytes = serde_json::to_vec(self)
            .map_err(|e| format!("Tuần tự hóa PIN hội thoại thất bại: {e}"))?;
        let protected_res = dpapi_protect(&json_bytes);
        zeroize_bytes(&mut json_bytes);
        let protected =
            protected_res.map_err(|e| format!("Mã hóa DPAPI PIN hội thoại thất bại: {e}"))?;
        let encoded = B64.encode(protected);
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("Không thể tạo thư mục lưu PIN hội thoại: {e}"))?;
        std::fs::write(dir.join(CONV_PINS_FILE_NAME), encoded)
            .map_err(|e| format!("Không thể ghi tệp PIN hội thoại: {e}"))?;
        Ok(())
    }

    pub fn load_saved() -> Self {
        Self::load_from_dir(&crate::storage::Storage::data_dir())
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to_dir(&crate::storage::Storage::data_dir())
    }
}

#[allow(dead_code)]
pub fn to_status_snapshot(
    rec: Option<&PinStoredRecord>,
    now_wall_ms: i64,
    recovery_qr_active: bool,
    recovery_error: Option<String>,
) -> PinStatusSnapshot {
    match rec {
        Some(r) => PinStatusSnapshot {
            has_pin: r.enabled || (!r.salt_b64.is_empty() && !r.hash_b64.is_empty()),
            enabled: r.enabled,
            locked: r.enabled && r.locked,
            auto_lock_secs: r.auto_lock_secs,
            failed_attempts: r.failed_attempts,
            cooldown_remaining_secs: remaining_cooldown_secs(r, now_wall_ms),
            recovery_qr_active,
            locked_uid: r.locked_uid.clone(),
            recovery_error,
        },
        None => PinStatusSnapshot {
            has_pin: false,
            enabled: false,
            locked: false,
            auto_lock_secs: DEFAULT_AUTO_LOCK_SECS,
            failed_attempts: 0,
            cooldown_remaining_secs: 0,
            recovery_qr_active,
            locked_uid: String::new(),
            recovery_error,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{
        constant_time_eq, format_timeout_label, pbkdf2_hmac_sha256, preset_index_for_secs,
        protect_pin_record_b64, remaining_cooldown_secs, setup_or_change_pin, to_status_snapshot,
        unprotect_pin_record_b64, validate_5_digit_pin, verify_pin_attempt, ConvPinStore,
        PinStoredRecord, AUTO_LOCK_PRESET_SECS, DEFAULT_AUTO_LOCK_SECS, PBKDF2_ITERATIONS,
    };
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    #[test]
    fn validate_5_digit_pin_accepts_only_5_ascii_digits() {
        for valid in ["00000", "12345", "98765", "04209"] {
            assert!(validate_5_digit_pin(valid).is_ok(), "{valid} should pass");
        }
        for invalid in [
            "",
            "1",
            "1234",
            "123456",
            " 1234",
            "1234 ",
            "1234\n",
            "1234a",
            "abcde",
            "12-34",
            "١٢٣٤٥",
            "１２３４５",
        ] {
            assert!(
                validate_5_digit_pin(invalid).is_err(),
                "{invalid:?} must fail"
            );
        }
    }

    #[test]
    fn timeout_presets_and_labels_map_correctly() {
        assert_eq!(DEFAULT_AUTO_LOCK_SECS, 300);
        assert_eq!(
            AUTO_LOCK_PRESET_SECS,
            &[30, 60, 120, 300, 600, 900, 1800, 3600, 0]
        );

        let expected = [
            (30, 0, "30 giây"),
            (60, 1, "1 phút"),
            (120, 2, "2 phút"),
            (300, 3, "5 phút"),
            (600, 4, "10 phút"),
            (900, 5, "15 phút"),
            (1800, 6, "30 phút"),
            (3600, 7, "60 phút"),
            (0, 8, "Không tự khóa"),
        ];
        for (secs, idx, label) in expected {
            assert_eq!(preset_index_for_secs(secs), idx);
            assert_eq!(format_timeout_label(secs), label);
        }

        // Small positive values snap to 30s (never to `0` disabled sentinel).
        assert_eq!(preset_index_for_secs(1), 0);
        assert_eq!(preset_index_for_secs(10), 0);
        assert_eq!(format_timeout_label(10), "30 giây");

        // Nearest positive preset selection & large ceiling fallback.
        assert_eq!(preset_index_for_secs(290), 3);
        assert_eq!(preset_index_for_secs(1000), 5);
        assert_eq!(preset_index_for_secs(99_999), 7);
    }

    #[test]
    fn pbkdf2_hmac_sha256_is_deterministic_and_matches_standard_vectors() {
        // Verified PBKDF2-HMAC-SHA256("password", "salt", 1)
        let expected_iter1: [u8; 32] = [
            0x12, 0x0f, 0xb6, 0xcf, 0xfc, 0xf8, 0xb3, 0x2c, 0x43, 0xe7, 0x22, 0x52, 0x56, 0xc4,
            0xf8, 0x37, 0xa8, 0x65, 0x48, 0xc9, 0x2c, 0xcc, 0x35, 0x48, 0x08, 0x05, 0x98, 0x7c,
            0xb7, 0x0b, 0xe1, 0x7b,
        ];
        // Verified PBKDF2-HMAC-SHA256("password", "salt", 4096)
        let expected_iter4096: [u8; 32] = [
            0xc5, 0xe4, 0x78, 0xd5, 0x92, 0x88, 0xc8, 0x41, 0xaa, 0x53, 0x0d, 0xb6, 0x84, 0x5c,
            0x4c, 0x8d, 0x96, 0x28, 0x93, 0xa0, 0x01, 0xce, 0x4e, 0x11, 0xa4, 0x96, 0x38, 0x73,
            0xaa, 0x98, 0x13, 0x4a,
        ];

        let d1a = pbkdf2_hmac_sha256(b"password", b"salt", 1).expect("pbkdf2 iter=1");
        let d1b = pbkdf2_hmac_sha256(b"password", b"salt", 1).expect("pbkdf2 iter=1 repeat");
        assert_eq!(d1a, d1b);
        assert_eq!(d1a, expected_iter1);

        let d4096 = pbkdf2_hmac_sha256(b"password", b"salt", 4096).expect("pbkdf2 iter=4096");
        assert_eq!(d4096, expected_iter4096);

        // Distinct random 16-byte salts for identical PINs
        let r1 = setup_or_change_pin("13579", 300, "uid-1".to_string()).expect("setup 1");
        let r2 = setup_or_change_pin("13579", 300, "uid-1".to_string()).expect("setup 2");
        assert_eq!(r1.iterations, PBKDF2_ITERATIONS);
        assert_ne!(r1.salt_b64, r2.salt_b64);
        assert_ne!(r1.hash_b64, r2.hash_b64);
        assert_eq!(B64.decode(&r1.salt_b64).expect("salt b64").len(), 16);
        assert_eq!(B64.decode(&r1.hash_b64).expect("hash b64").len(), 32);
    }

    #[test]
    fn constant_time_eq_validates_lengths_and_all_bytes() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"bbcdef"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    #[test]
    fn dpapi_envelope_roundtrip_and_tamper_rejection() {
        assert_eq!(unprotect_pin_record_b64("").expect("empty -> None"), None);
        assert_eq!(
            unprotect_pin_record_b64("   \r\n\t ").expect("whitespace -> None"),
            None
        );

        let mut rec = setup_or_change_pin("24680", 600, "998877".to_string()).expect("setup");
        rec.locked = true;
        rec.failed_attempts = 2;

        let sealed = protect_pin_record_b64(&rec).expect("dpapi seal");
        assert!(!sealed.contains("24680"));
        assert!(!sealed.contains("998877"));

        let restored = unprotect_pin_record_b64(&sealed)
            .expect("dpapi unseal")
            .expect("some record");
        assert_eq!(restored, rec);

        // Malformed base64 -> Err
        assert!(unprotect_pin_record_b64("!!!not-base64!!!").is_err());

        // Tampered DPAPI ciphertext -> Err (fail-closed)
        let mut raw_bytes = B64.decode(&sealed).expect("valid b64");
        let last = raw_bytes.len() - 1;
        raw_bytes[last] ^= 0xFF;
        let tampered = B64.encode(&raw_bytes);
        assert!(unprotect_pin_record_b64(&tampered).is_err());

        // Unsupported version / corrupted schema inside DPAPI -> Err (fail-closed)
        let mut bad_ver = rec.clone();
        bad_ver.version = 99;
        let sealed_bad_ver = protect_pin_record_b64(&bad_ver).expect("seal bad ver");
        assert!(unprotect_pin_record_b64(&sealed_bad_ver).is_err());

        let invalid_json_blob =
            crate::win_native::dpapi_protect(br#"{"version":1}"#).expect("protect bad json");
        assert!(unprotect_pin_record_b64(&B64.encode(invalid_json_blob)).is_err());
    }

    #[test]
    fn verify_pin_attempt_escalates_cooldown_and_resets_on_unlock() {
        let mut rec = setup_or_change_pin("54321", 300, "uid-abc".to_string()).expect("setup");
        rec.locked = true;
        let mut now_ms: i64 = 1_700_000_000_000;

        // Attempts 1..=3: 0s cooldown
        for expected_attempts in 1..=3 {
            let ok = verify_pin_attempt(&mut rec, "00000", now_ms).expect("wrong pin ok=false");
            assert!(!ok);
            assert_eq!(rec.failed_attempts, expected_attempts);
            assert_eq!(remaining_cooldown_secs(&rec, now_ms), 0);
            assert!(rec.locked);
        }

        // Escalating penalties: 4 => 15s, 5 => 30s, 6 => 60s, 7 => 120s, 8 => 300s, 9 => 300s
        let schedule = [(4, 15), (5, 30), (6, 60), (7, 120), (8, 300), (9, 300)];
        for (expected_attempts, expected_secs) in schedule {
            let ok = verify_pin_attempt(&mut rec, "11111", now_ms).expect("wrong pin ok=false");
            assert!(!ok);
            assert_eq!(rec.failed_attempts, expected_attempts);
            assert_eq!(remaining_cooldown_secs(&rec, now_ms), expected_secs);

            // Even the right PIN is blocked during active cooldown without mutating attempt count.
            let mid_cooldown = now_ms + i64::from(expected_secs) * 1_000 - 1;
            assert_eq!(remaining_cooldown_secs(&rec, mid_cooldown), 1);
            assert!(verify_pin_attempt(&mut rec, "54321", mid_cooldown).is_err());
            assert_eq!(rec.failed_attempts, expected_attempts);

            now_ms += i64::from(expected_secs) * 1_000;
            assert_eq!(remaining_cooldown_secs(&rec, now_ms), 0);
        }

        // Correct PIN after cooldown expires resets counters and unlocks.
        let unlocked = verify_pin_attempt(&mut rec, "54321", now_ms).expect("valid unlock");
        assert!(unlocked);
        assert_eq!(rec.failed_attempts, 0);
        assert_eq!(rec.cooldown_until_ms, 0);
        assert!(!rec.locked);
    }

    #[test]
    fn remaining_cooldown_caps_backward_clock_skew() {
        let mut rec = setup_or_change_pin("11223", 300, "uid-skew".to_string()).expect("setup");
        let now_ms: i64 = 1_700_000_000_000;

        // No cooldown set even if wall clock is negative or zero.
        assert_eq!(remaining_cooldown_secs(&rec, 0), 0);
        assert_eq!(remaining_cooldown_secs(&rec, -5_000), 0);

        // Simulate 7-day backward clock skew relative to stored cooldown_until_ms.
        rec.failed_attempts = 4;
        rec.cooldown_until_ms = now_ms + 7 * 86_400 * 1_000;
        assert_eq!(remaining_cooldown_secs(&rec, now_ms), 300);

        // Attempting verification clamps skewed cooldown_until_ms to <= now + 300s.
        assert!(verify_pin_attempt(&mut rec, "11223", now_ms).is_err());
        assert_eq!(rec.cooldown_until_ms, now_ms + 300_000);
        assert_eq!(remaining_cooldown_secs(&rec, now_ms + 300_000), 0);
        assert!(verify_pin_attempt(&mut rec, "11223", now_ms + 300_000).expect("unlock after cap"));
    }

    #[test]
    fn to_status_snapshot_maps_none_and_active_record() {
        let none_snap = to_status_snapshot(None, 1_000, true, Some("qr err".to_string()));
        assert!(!none_snap.has_pin);
        assert!(!none_snap.enabled);
        assert!(!none_snap.locked);
        assert_eq!(none_snap.auto_lock_secs, DEFAULT_AUTO_LOCK_SECS);
        assert_eq!(none_snap.failed_attempts, 0);
        assert_eq!(none_snap.cooldown_remaining_secs, 0);
        assert!(none_snap.recovery_qr_active);
        assert_eq!(none_snap.locked_uid, "");
        assert_eq!(none_snap.recovery_error.as_deref(), Some("qr err"));

        let mut rec = PinStoredRecord {
            version: 1,
            enabled: true,
            salt_b64: "c2FsdA==".to_string(),
            hash_b64: "aGFzaA==".to_string(),
            iterations: PBKDF2_ITERATIONS,
            auto_lock_secs: 900,
            failed_attempts: 4,
            cooldown_until_ms: 20_000,
            locked: true,
            locked_uid: "zalo-42".to_string(),
        };
        let snap = to_status_snapshot(Some(&rec), 5_500, false, None);
        assert!(snap.has_pin);
        assert!(snap.enabled);
        assert!(snap.locked);
        assert_eq!(snap.auto_lock_secs, 900);
        assert_eq!(snap.failed_attempts, 4);
        assert_eq!(snap.cooldown_remaining_secs, 15);
        assert!(!snap.recovery_qr_active);
        assert_eq!(snap.locked_uid, "zalo-42");
        assert_eq!(snap.recovery_error, None);

        // Disabled record never reports `locked == true`
        rec.enabled = false;
        let disabled_snap = to_status_snapshot(Some(&rec), 25_000, false, None);
        assert!(disabled_snap.has_pin);
        assert!(!disabled_snap.enabled);
        assert!(!disabled_snap.locked);
        assert_eq!(disabled_snap.cooldown_remaining_secs, 0);
    }

    #[test]
    fn conv_pin_store_setup_verify_change_remove_cooldown_and_dpapi_roundtrip() {
        let mut store = ConvPinStore::default();
        assert!(!store.has_pin("u1"));
        assert_eq!(store.count(), 0);
        assert!(store.setup_pin("", "12345", true).is_err());
        assert!(store.setup_pin("u1", "1234", true).is_err());

        // Setup 2 independent conversations with different PINs & auto-relock policies
        store.setup_pin("u1", "13579", true).expect("setup u1");
        store.setup_pin("g2", "24680", false).expect("setup g2");
        assert!(store.has_pin("u1"));
        assert!(store.has_pin("g2"));
        assert_eq!(store.count(), 2);
        assert!(store.auto_relock_on_switch("u1"));
        assert!(!store.auto_relock_on_switch("g2"));

        // Verify independence & cooldown escalation on u1 only
        let now_ms: i64 = 1_700_000_000_000;
        assert!(!store.verify_pin("u1", "24680", now_ms).expect("mismatch"));
        assert!(store.verify_pin("g2", "24680", now_ms).expect("match g2"));
        assert!(!store.verify_pin("u1", "00000", now_ms + 100).unwrap());
        assert!(!store.verify_pin("u1", "00000", now_ms + 200).unwrap());
        assert!(!store.verify_pin("u1", "00000", now_ms + 300).unwrap());
        assert_eq!(store.remaining_cooldown_secs("u1", now_ms + 300), 15);
        assert!(store.verify_pin("u1", "13579", now_ms + 1_000).is_err());
        assert!(store.verify_pin("g2", "24680", now_ms + 1_000).expect("g2 unaffected"));
        assert!(store.verify_pin("u1", "13579", now_ms + 15_300).expect("unlock u1"));
        assert_eq!(store.remaining_cooldown_secs("u1", now_ms + 15_300), 0);

        // Change PIN on u1
        assert!(store.change_pin("u1", "99999", "55555", now_ms + 20_000).is_err());
        store
            .change_pin("u1", "13579", "55555", now_ms + 20_000)
            .expect("change pin");
        assert!(store.verify_pin("u1", "55555", now_ms + 20_100).expect("new pin"));

        // DPAPI persistence roundtrip + tamper detection
        let dir = std::env::temp_dir().join(format!(
            "lvz_conv_pin_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        store.save_to_dir(&dir).expect("save conv pins");
        let reloaded = ConvPinStore::load_from_dir(&dir);
        assert!(reloaded.load_error.is_none());
        assert_eq!(reloaded.count(), 2);
        assert!(!reloaded.auto_relock_on_switch("g2"));

        // Remove u1 with current PIN + force_remove_pin g2
        let mut store2 = reloaded;
        assert!(store2.remove_pin("u1", "13579", now_ms + 30_000).is_err());
        store2
            .remove_pin("u1", "55555", now_ms + 30_000)
            .expect("remove u1");
        assert!(!store2.has_pin("u1"));
        assert!(store2.force_remove_pin("g2"));
        assert_eq!(store2.count(), 0);

        // Tampered blob yields non-panicking load_error
        std::fs::write(dir.join("conv_pins.dat"), "corrupted-dpapi-data").expect("write corrupt");
        let bad = ConvPinStore::load_from_dir(&dir);
        assert!(bad.load_error.is_some());
        assert_eq!(bad.count(), 0);
    }
}
