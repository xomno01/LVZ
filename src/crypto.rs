//! Verified Zalo 26.11.20.3672 cryptography and WebSocket binary framing.

use crate::config::{API_VERSION, PARAM_CIPHER_KEY, SIGNKEY_PREFIX, ws_enc};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::{
    aead::{consts::U16, Aead, KeyInit, Payload},
    AesGcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use md5::{Digest, Md5};
use percent_encoding::percent_decode_str;
use rand::RngCore;
use std::collections::BTreeMap;
use std::io::Read;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes192CbcEnc = cbc::Encryptor<Aes192>;
type Aes256CbcEnc = cbc::Encryptor<Aes256>;

type Aes128CbcDec = cbc::Decryptor<Aes128>;
type Aes192CbcDec = cbc::Decryptor<Aes192>;
type Aes256CbcDec = cbc::Decryptor<Aes256>;

type Aes128Gcm16 = AesGcm<Aes128, U16>;
type Aes256Gcm16 = AesGcm<Aes256, U16>;

const ZERO_IV: [u8; 16] = [0u8; 16];

/// Hard upper bound on inflated WebSocket frame payloads (32 MiB) to stop decompression bombs.
pub const MAX_WS_INFLATE: usize = 32 * 1024 * 1024;

pub(crate) fn aes_cbc_encrypt(key: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let pos = plaintext.len();
    let mut buf = Vec::with_capacity(pos + 16);
    buf.extend_from_slice(plaintext);
    buf.resize(pos + 16, 0);

    let ct = match key.len() {
        16 => Aes128CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-128 init err: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pos)
            .map_err(|e| format!("AES-128 pad err: {e}"))?,
        24 => Aes192CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-192 init err: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pos)
            .map_err(|e| format!("AES-192 pad err: {e}"))?,
        32 => Aes256CbcEnc::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-256 init err: {e}"))?
            .encrypt_padded_mut::<Pkcs7>(&mut buf, pos)
            .map_err(|e| format!("AES-256 pad err: {e}"))?,
        n => return Err(format!("Unsupported AES key length: {n} bytes")),
    };
    Ok(ct.to_vec())
}

pub(crate) fn aes_cbc_decrypt(key: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = ciphertext.to_vec();
    let plain = match key.len() {
        16 => Aes128CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-128 init err: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| format!("AES-128 decrypt err: {e}"))?,
        24 => Aes192CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-192 init err: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| format!("AES-192 decrypt err: {e}"))?,
        32 => Aes256CbcDec::new_from_slices(key, &ZERO_IV)
            .map_err(|e| format!("AES-256 init err: {e}"))?
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|e| format!("AES-256 decrypt err: {e}"))?,
        n => return Err(format!("Unsupported AES key length: {n} bytes")),
    };
    Ok(plain.to_vec())
}

fn split_even_odd(s: &str) -> (Vec<char>, Vec<char>) {
    let mut even = Vec::with_capacity(s.len() / 2 + 1);
    let mut odd = Vec::with_capacity(s.len() / 2 + 1);
    for (idx, ch) in s.chars().enumerate() {
        if idx % 2 == 0 {
            even.push(ch);
        } else {
            odd.push(ch);
        }
    }
    (even, odd)
}

pub fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

#[derive(Debug, Clone)]
pub struct ParamsEncryptor {
    pub api_type: u32,
    pub zcid: String,
    pub zcid_ext: String,
    pub enc_ver: String,
    pub encrypt_key: String,
}

impl ParamsEncryptor {
    pub fn new_with_type(
        api_type: u32,
        imei: &str,
        first_launch_time_ms: i64,
    ) -> Result<Self, String> {
        let zcid_ext = random_hex(6);
        Self::with_zcid_ext(api_type, imei, first_launch_time_ms, &zcid_ext)
    }

    pub fn with_zcid_ext(
        api_type: u32,
        imei: &str,
        first_launch_time_ms: i64,
        zcid_ext: &str,
    ) -> Result<Self, String> {
        if imei.is_empty() || first_launch_time_ms <= 0 || zcid_ext.is_empty() {
            return Err("Invalid parameters for ParamsEncryptor".to_string());
        }
        let zcid_plain = format!("{api_type},{imei},{first_launch_time_ms}");
        let zcid_bytes = aes_cbc_encrypt(PARAM_CIPHER_KEY.as_bytes(), zcid_plain.as_bytes())?;
        let zcid = hex::encode_upper(zcid_bytes);

        let md5_upper = format!("{:X}", Md5::digest(zcid_ext.as_bytes()));
        let (n_even, _) = split_even_odd(&md5_upper);
        let (zcid_even, mut zcid_odd) = split_even_odd(&zcid);

        if n_even.len() < 8 || zcid_even.len() < 12 || zcid_odd.len() < 12 {
            return Err("Derived key material shorter than expected".to_string());
        }
        zcid_odd.reverse();

        let mut enk = String::with_capacity(32);
        enk.extend(n_even[..8].iter());
        enk.extend(zcid_even[..12].iter());
        enk.extend(zcid_odd[..12].iter());

        Ok(Self {
            api_type,
            zcid,
            zcid_ext: zcid_ext.to_string(),
            enc_ver: "v2".to_string(),
            encrypt_key: enk,
        })
    }

    /// Encrypts `json_payload` and produces the signed query parameter map (`zcid`, `zcid_ext`,
    /// `enc_ver`, `params`, `type`, `client_version`, `signkey`).
    pub fn build_signed_params(
        &self,
        api_name: &str,
        json_payload: &str,
    ) -> Result<BTreeMap<String, String>, String> {
        let enc_bytes = aes_cbc_encrypt(self.encrypt_key.as_bytes(), json_payload.as_bytes())?;
        let enc_b64 = B64.encode(enc_bytes);

        let mut map = BTreeMap::new();
        map.insert("zcid".to_string(), self.zcid.clone());
        map.insert("zcid_ext".to_string(), self.zcid_ext.clone());
        map.insert("enc_ver".to_string(), self.enc_ver.clone());
        map.insert("params".to_string(), enc_b64);
        map.insert("type".to_string(), self.api_type.to_string());
        map.insert("client_version".to_string(), API_VERSION.to_string());

        let signkey = get_sign_key(api_name, &map);
        map.insert("signkey".to_string(), signkey);
        Ok(map)
    }

    /// Decrypts the `data` field of an encrypted login API response (`reqqr`, `getLoginInfo`, etc.).
    pub fn decrypt_resp(&self, encrypted_data: &str) -> Result<String, String> {
        let percent_decoded = percent_decode_str(encrypted_data)
            .decode_utf8()
            .map_err(|e| format!("URL decode error: {e}"))?;
        let raw = B64
            .decode(percent_decoded.as_bytes())
            .map_err(|e| format!("Base64 decode error: {e}"))?;
        let plain = aes_cbc_decrypt(self.encrypt_key.as_bytes(), &raw)?;
        String::from_utf8(plain).map_err(|e| format!("UTF-8 decode error: {e}"))
    }
}

/// Verified `getSignKey(apiName, paramsObj)` algorithm:
/// `md5("zsecure" + apiName + sortedKeysValues)` -> lowercase hex.
pub fn get_sign_key(api_name: &str, params: &BTreeMap<String, String>) -> String {
    let mut acc = String::with_capacity(64);
    acc.push_str(SIGNKEY_PREFIX);
    acc.push_str(api_name);
    for val in params.values() {
        acc.push_str(val);
    }
    format!("{:x}", Md5::digest(acc.as_bytes()))
}

/// Session-key encryption (`zpw_enk` base64 key, AES-CBC-PKCS7, zero IV) -> Base64 string.
pub fn session_encode_aes(zpw_enk_b64: &str, plaintext: &str) -> Result<String, String> {
    let key = B64
        .decode(zpw_enk_b64.trim())
        .map_err(|e| format!("Invalid zpw_enk base64: {e}"))?;
    let ct = aes_cbc_encrypt(&key, plaintext.as_bytes())?;
    Ok(B64.encode(ct))
}

/// Session-key decryption (`zpw_enk` base64 key, percent-decode, base64-decode, AES-CBC-PKCS7).
pub fn session_decode_aes(zpw_enk_b64: &str, ciphertext_b64: &str) -> Result<String, String> {
    let key = B64
        .decode(zpw_enk_b64.trim())
        .map_err(|e| format!("Invalid zpw_enk base64: {e}"))?;
    let percent_decoded = percent_decode_str(ciphertext_b64.trim())
        .decode_utf8()
        .map_err(|e| format!("Session URL decode error: {e}"))?;
    let raw = B64
        .decode(percent_decoded.as_bytes())
        .map_err(|e| format!("Session base64 decode error: {e}"))?;
    let plain = aes_cbc_decrypt(&key, &raw)?;
    String::from_utf8(plain).map_err(|e| format!("Session UTF-8 decode error: {e}"))
}

/// Builds a binary WebSocket frame: `[version: u8, cmd: u16 LE, sub_cmd: u8, ...json_bytes]`.
pub fn ws_build_frame(version: u8, cmd: u16, sub_cmd: u8, json_body: Option<&str>) -> Vec<u8> {
    let body_bytes = json_body.map(|s| s.as_bytes()).unwrap_or(&[]);
    let mut out = Vec::with_capacity(4 + body_bytes.len());
    out.push(version);
    out.extend_from_slice(&cmd.to_le_bytes());
    out.push(sub_cmd);
    out.extend_from_slice(body_bytes);
    out
}

/// Parses a binary WebSocket frame header: returns `(version, cmd, sub_cmd, payload_bytes)`.
pub fn ws_parse_header(frame: &[u8]) -> Option<(u8, u16, u8, &[u8])> {
    if frame.len() < 4 {
        return None;
    }
    let version = frame[0];
    let cmd = u16::from_le_bytes([frame[1], frame[2]]);
    let sub_cmd = frame[3];
    Some((version, cmd, sub_cmd, &frame[4..]))
}

enum InflateErr {
    LimitExceeded(usize),
    Codec(String),
}

fn read_bounded_inflate<R: Read>(decoder: R, max_bytes: usize) -> Result<Vec<u8>, InflateErr> {
    let mut out = Vec::new();
    let mut limited = decoder.take((max_bytes as u64).saturating_add(1));
    limited
        .read_to_end(&mut out)
        .map_err(|e| InflateErr::Codec(format!("Inflate failed: {e}")))?;
    if out.len() > max_bytes {
        return Err(InflateErr::LimitExceeded(max_bytes));
    }
    Ok(out)
}

fn decompress_zlib_or_raw_with_limit(bytes: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        match read_bounded_inflate(GzDecoder::new(bytes), max_bytes) {
            Ok(out) if !out.is_empty() => return Ok(out),
            Err(InflateErr::LimitExceeded(lim)) => {
                return Err(format!("Inflate payload exceeds {lim} bytes limit"));
            }
            _ => {}
        }
    }
    match read_bounded_inflate(ZlibDecoder::new(bytes), max_bytes) {
        Ok(out) if !out.is_empty() => return Ok(out),
        Err(InflateErr::LimitExceeded(lim)) => {
            return Err(format!("Inflate payload exceeds {lim} bytes limit"));
        }
        _ => {}
    }
    match read_bounded_inflate(DeflateDecoder::new(bytes), max_bytes) {
        Ok(out) => Ok(out),
        Err(InflateErr::LimitExceeded(lim)) => {
            Err(format!("Inflate payload exceeds {lim} bytes limit"))
        }
        Err(InflateErr::Codec(e)) => Err(e),
    }
}

fn decompress_zlib_or_raw(bytes: &[u8]) -> Result<Vec<u8>, String> {
    decompress_zlib_or_raw_with_limit(bytes, MAX_WS_INFLATE)
}

fn aes_gcm_16_decrypt(key: &[u8], iv: &[u8], aad: &[u8], ct_and_tag: &[u8]) -> Result<Vec<u8>, String> {
    let nonce = Nonce::<U16>::from_slice(iv);
    let payload = Payload {
        msg: ct_and_tag,
        aad,
    };
    match key.len() {
        16 => {
            let cipher = Aes128Gcm16::new_from_slice(key)
                .map_err(|e| format!("AES-128-GCM key err: {e}"))?;
            cipher
                .decrypt(nonce, payload)
                .map_err(|e| format!("AES-128-GCM decrypt err: {e}"))
        }
        32 => {
            let cipher = Aes256Gcm16::new_from_slice(key)
                .map_err(|e| format!("AES-256-GCM key err: {e}"))?;
            cipher
                .decrypt(nonce, payload)
                .map_err(|e| format!("AES-256-GCM decrypt err: {e}"))
        }
        n => Err(format!("Unsupported AES-GCM key length: {n}")),
    }
}

/// Decrypts & decompresses a WebSocket envelope payload (`encrypt` = 0, 1, 2, or 3).
pub fn ws_decrypt_and_decompress(
    encrypt_mode: u8,
    data_str: &str,
    cipher_key_b64: Option<&str>,
) -> Result<String, String> {
    match encrypt_mode {
        ws_enc::PLAIN => Ok(data_str.to_string()),
        ws_enc::BASE64_INFLATE => {
            let raw = B64
                .decode(data_str.trim())
                .map_err(|e| format!("WS mode 1 b64 err: {e}"))?;
            let inflated = decompress_zlib_or_raw(&raw)?;
            String::from_utf8(inflated).map_err(|e| format!("WS mode 1 utf8 err: {e}"))
        }
        ws_enc::AES_GCM_INFLATE | ws_enc::AES_GCM_PLAIN => {
            let key_b64 = cipher_key_b64.ok_or_else(|| "Missing WS _cipherKey".to_string())?;
            let key_bytes = B64
                .decode(key_b64.trim())
                .map_err(|e| format!("Invalid WS _cipherKey b64: {e}"))?;
            let percent_decoded = percent_decode_str(data_str.trim())
                .decode_utf8()
                .map_err(|e| format!("WS percent decode err: {e}"))?;
            let raw = B64
                .decode(percent_decoded.as_bytes())
                .map_err(|e| format!("WS ciphertext b64 err: {e}"))?;
            if raw.len() < 48 {
                return Err(format!(
                    "WS AES-GCM payload too short: {} bytes (< 48)",
                    raw.len()
                ));
            }
            let iv = &raw[..16];
            let aad = &raw[16..32];
            let ct = &raw[32..];
            let plain = aes_gcm_16_decrypt(&key_bytes, iv, aad, ct)?;
            let final_bytes = if encrypt_mode == ws_enc::AES_GCM_INFLATE {
                decompress_zlib_or_raw(&plain)?
            } else {
                plain
            };
            String::from_utf8(final_bytes).map_err(|e| format!("WS utf8 err: {e}"))
        }
        other => Err(format!("Unsupported WS encrypt mode: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{
        write::{GzEncoder, ZlibEncoder},
        Compression,
    };
    use std::io::Write;

    #[test]
    fn params_encryptor_roundtrip_and_signkey() {
        let enc =
            ParamsEncryptor::with_zcid_ext(30, "test-imei-1234", 1_700_000_000_000, "abc123")
                .expect("ParamsEncryptor init");
        assert_eq!(enc.encrypt_key.len(), 32);
        assert!(enc.zcid.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));

        let payload = r#"{"imei":"test-imei-1234","language":"vi"}"#;
        let signed = enc
            .build_signed_params("reqqr", payload)
            .expect("build_signed_params");
        assert_eq!(signed.get("enc_ver").unwrap(), "v2");
        assert_eq!(signed.get("type").unwrap(), "30");
        assert_eq!(signed.get("client_version").unwrap(), "698");
        assert_eq!(signed.get("signkey").unwrap().len(), 32);

        // Encrypt response using the derived `enk` and ensure decrypt_resp recovers it.
        let fake_resp_json = r#"{"error_code":0,"qr_cnt":"hello-zalo-vn"}"#;
        let ct = aes_cbc_encrypt(enc.encrypt_key.as_bytes(), fake_resp_json.as_bytes()).unwrap();
        let ct_b64 = B64.encode(ct);
        let recovered = enc.decrypt_resp(&ct_b64).expect("decrypt_resp");
        assert_eq!(recovered, fake_resp_json);

        let pc_enc =
            ParamsEncryptor::with_zcid_ext(24, "test-imei-1234", 1_700_000_000_000, "abc123")
                .expect("PC ParamsEncryptor init");
        let pc_signed = pc_enc
            .build_signed_params("reqqr", payload)
            .expect("pc build_signed_params");
        assert_eq!(pc_signed.get("type").map(String::as_str), Some("24"));
        assert_ne!(pc_enc.zcid, enc.zcid);
        assert_ne!(pc_signed.get("signkey"), signed.get("signkey"));
    }

    #[test]
    fn session_cipher_16_and_32_byte_keys_vietnamese() {
        let text = r#"{"message":"Chào бро! Zalo native siêu nhẹ 🚀"}"#;
        for key_bytes in [vec![0x11u8; 16], vec![0x22u8; 32]] {
            let key_b64 = B64.encode(key_bytes);
            let encoded = session_encode_aes(&key_b64, text).expect("encode");
            let decoded = session_decode_aes(&key_b64, &encoded).expect("decode");
            assert_eq!(decoded, text);
        }
    }

    #[test]
    fn ws_frame_header_roundtrip() {
        let frame = ws_build_frame(1, 501, 2, Some(r#"{"ok":true}"#));
        let (ver, cmd, sub, body) = ws_parse_header(&frame).expect("header");
        assert_eq!(ver, 1);
        assert_eq!(cmd, 501);
        assert_eq!(sub, 2);
        assert_eq!(std::str::from_utf8(body).unwrap(), r#"{"ok":true}"#);
    }

    #[test]
    fn ws_decrypt_all_modes() {
        let sample = r#"{"error_code":0,"data":{"msgs":[{"content":"Tin nhắn realtime"}]}}"#;

        // Mode 0: plain
        assert_eq!(
            ws_decrypt_and_decompress(ws_enc::PLAIN, sample, None).unwrap(),
            sample
        );

        // Mode 1: base64(zlib(sample))
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(sample.as_bytes()).unwrap();
        let compressed = z.finish().unwrap();
        let m1 = B64.encode(&compressed);
        assert_eq!(
            ws_decrypt_and_decompress(ws_enc::BASE64_INFLATE, &m1, None).unwrap(),
            sample
        );

        // Mode 2 & 3: AES-GCM with 16-byte nonce + 16-byte AAD + ciphertext+tag
        let key_bytes = [0x42u8; 32];
        let key_b64 = B64.encode(key_bytes);
        let cipher = Aes256Gcm16::new_from_slice(&key_bytes).unwrap();
        let iv = [0x01u8; 16];
        let aad = [0x02u8; 16];
        let nonce = Nonce::<U16>::from_slice(&iv);

        // Mode 2 (zlib + AES-GCM)
        let ct2 = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &compressed,
                    aad: &aad,
                },
            )
            .unwrap();
        let mut blob2 = Vec::new();
        blob2.extend_from_slice(&iv);
        blob2.extend_from_slice(&aad);
        blob2.extend_from_slice(&ct2);
        let b64_2 = B64.encode(blob2);
        assert_eq!(
            ws_decrypt_and_decompress(ws_enc::AES_GCM_INFLATE, &b64_2, Some(&key_b64)).unwrap(),
            sample
        );

        // Mode 2 (GZIP + AES-GCM — exact live Zalo 26.11.20 AUTHEN format)
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(sample.as_bytes()).unwrap();
        let gz_compressed = gz.finish().unwrap();
        let ct2_gz = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &gz_compressed,
                    aad: &aad,
                },
            )
            .unwrap();
        let mut blob2_gz = Vec::new();
        blob2_gz.extend_from_slice(&iv);
        blob2_gz.extend_from_slice(&aad);
        blob2_gz.extend_from_slice(&ct2_gz);
        let b64_2_gz = B64.encode(blob2_gz);
        assert_eq!(
            ws_decrypt_and_decompress(ws_enc::AES_GCM_INFLATE, &b64_2_gz, Some(&key_b64))
                .unwrap(),
            sample
        );

        // Mode 3 (plain UTF-8 + AES-GCM)
        let ct3 = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: sample.as_bytes(),
                    aad: &aad,
                },
            )
            .unwrap();
        let mut blob3 = Vec::new();
        blob3.extend_from_slice(&iv);
        blob3.extend_from_slice(&aad);
        blob3.extend_from_slice(&ct3);
        let b64_3 = B64.encode(blob3);
        assert_eq!(
            ws_decrypt_and_decompress(ws_enc::AES_GCM_PLAIN, &b64_3, Some(&key_b64)).unwrap(),
            sample
        );
    }

    #[test]
    fn decompress_zlib_or_raw_rejects_decompression_bomb() {
        // Small custom-limit check for gzip and zlib streams.
        let payload_64k = vec![0u8; 64 * 1024];
        let mut gz = GzEncoder::new(Vec::new(), Compression::best());
        gz.write_all(&payload_64k).unwrap();
        let gz_bytes = gz.finish().unwrap();
        let err_gz = decompress_zlib_or_raw_with_limit(&gz_bytes, 4096)
            .expect_err("gzip bomb must be rejected");
        assert!(err_gz.contains("exceeds"), "got: {err_gz}");

        let mut z = ZlibEncoder::new(Vec::new(), Compression::best());
        z.write_all(&payload_64k).unwrap();
        let z_bytes = z.finish().unwrap();
        let err_z = decompress_zlib_or_raw_with_limit(&z_bytes, 4096)
            .expect_err("zlib bomb must be rejected");
        assert!(err_z.contains("exceeds"), "got: {err_z}");

        // Exact boundary passes cleanly.
        let ok = decompress_zlib_or_raw_with_limit(&z_bytes, payload_64k.len())
            .expect("exact limit must pass");
        assert_eq!(ok.len(), payload_64k.len());

        // Real >32 MiB decompression bomb (compresses to ~34 KB of zeros) rejected via WS API.
        let chunk = vec![0u8; 1024 * 1024];
        let mut big_z = ZlibEncoder::new(Vec::new(), Compression::fast());
        for _ in 0..33 {
            big_z.write_all(&chunk).unwrap();
        }
        let bomb = big_z.finish().unwrap();
        let err_ws = ws_decrypt_and_decompress(ws_enc::BASE64_INFLATE, &B64.encode(&bomb), None)
            .expect_err("33 MiB WS inflate bomb must be rejected");
        assert!(err_ws.contains("exceeds"), "got: {err_ws}");
    }
}
