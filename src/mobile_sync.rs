//! Native Mobile-to-PC CrossDB transfer sync crypto, XZ/LZMA extraction,
//! `BinNet` binary parser, and SQLite conversation/message importer.
//!
//! All crypto, framing, container headers, and `BinNet` wire tags match
//! Zalo Desktop build `26.11.20.3672` (`main-startup.js`, `shared-worker.js`,
//! and `db-cross-v4-native.node`).

use crate::models::ChatMessage;
use crate::protocol::normalize_ts_ms;
use aes::Aes128;
use aes::Aes256;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use cbc::cipher::{generic_array::GenericArray, BlockDecryptMut, KeyIvInit};
use md5::{Digest, Md5};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::{Cursor, Write};
use std::ptr;

const MAX_DECOMPRESSED_BYTES: usize = 1024 * 1024 * 1024;
const MAX_V2_FILES: usize = 50_000;
const MAX_V2_FILENAME_BYTES: usize = 4096;
const MAX_LZMA_DICT_BYTES: u32 = 64 * 1024 * 1024;

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl Write for BoundedWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.buf.len().saturating_add(data.len());
        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("decompressed payload exceeds {} bytes limit", self.limit),
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct TocFileWriter {
    toc: Vec<(String, usize)>,
    files: Vec<(String, Vec<u8>)>,
    cur_idx: usize,
    cur_buf: Vec<u8>,
    total_written: usize,
    limit: usize,
}

impl TocFileWriter {
    fn new(toc: Vec<(String, usize)>, limit: usize) -> Self {
        let cap = toc.len();
        let mut w = Self {
            toc,
            files: Vec::with_capacity(cap),
            cur_idx: 0,
            cur_buf: Vec::new(),
            total_written: 0,
            limit,
        };
        w.flush_zero_sized();
        w
    }

    fn flush_zero_sized(&mut self) {
        while self.cur_idx < self.toc.len() && self.toc[self.cur_idx].1 == 0 {
            let name = std::mem::take(&mut self.toc[self.cur_idx].0);
            self.files.push((name, Vec::new()));
            self.cur_idx += 1;
        }
    }
}

impl Write for TocFileWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let next = self.total_written.saturating_add(data.len());
        if next > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("decompressed payload exceeds {} bytes limit", self.limit),
            ));
        }
        let mut rem = data;
        while !rem.is_empty() && self.cur_idx < self.toc.len() {
            let target_sz = self.toc[self.cur_idx].1;
            if self.cur_buf.is_empty() && target_sz > 0 {
                self.cur_buf.reserve(target_sz.min(4 * 1024 * 1024));
            }
            let need = target_sz - self.cur_buf.len();
            let take = need.min(rem.len());
            self.cur_buf.extend_from_slice(&rem[..take]);
            rem = &rem[take..];
            if self.cur_buf.len() == target_sz {
                let name = std::mem::take(&mut self.toc[self.cur_idx].0);
                let buf = std::mem::take(&mut self.cur_buf);
                self.files.push((name, buf));
                self.cur_idx += 1;
                self.flush_zero_sized();
            }
        }
        self.total_written = next;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn validate_lzma_header(data: &[u8]) -> Result<(), String> {
    if data.len() < 13 {
        return Err(format!("LZMA header truncated ({} bytes < 13)", data.len()));
    }
    if data[0] >= 225 {
        return Err(format!("Invalid LZMA properties byte: {}", data[0]));
    }
    let dict_size = u32::from_le_bytes([data[1], data[2], data[3], data[4]]);
    if dict_size > MAX_LZMA_DICT_BYTES {
        return Err(format!(
            "LZMA dictionary size {dict_size} exceeds {MAX_LZMA_DICT_BYTES} bytes limit"
        ));
    }
    let unpacked_size = u64::from_le_bytes([
        data[5], data[6], data[7], data[8], data[9], data[10], data[11], data[12],
    ]);
    if unpacked_size != u64::MAX && unpacked_size > MAX_DECOMPRESSED_BYTES as u64 {
        return Err(format!(
            "LZMA declared uncompressed size {unpacked_size} exceeds {MAX_DECOMPRESSED_BYTES} bytes limit"
        ));
    }
    Ok(())
}

struct InMemorySqlite {
    conn: Connection,
    was_wal_header: bool,
}

impl InMemorySqlite {
    fn open_read_only(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 100 || !bytes.starts_with(b"SQLite format 3\0") {
            return Err("Invalid SQLite header".to_string());
        }
        let sz: i64 = bytes
            .len()
            .try_into()
            .map_err(|_| "SQLite buffer too large".to_string())?;
        let alloc_sz: rusqlite::ffi::sqlite3_uint64 = bytes
            .len()
            .try_into()
            .map_err(|_| "SQLite buffer too large".to_string())?;
        let is_wal = bytes[18] == 2 || bytes[19] == 2;
        let conn = Connection::open_in_memory().map_err(|e| format!("open_in_memory: {e}"))?;

        // Allocate SQLite-owned memory via sqlite3_malloc64 and transfer ownership via
        // SQLITE_DESERIALIZE_FREEONCLOSE (SQLite frees it on both close and internal deserialize
        // errors), completely eliminating Rust Box/Stacked-Borrows aliasing UB.
        let raw_buf = unsafe { rusqlite::ffi::sqlite3_malloc64(alloc_sz) } as *mut u8;
        if raw_buf.is_null() {
            return Err(format!("sqlite3_malloc64 failed for {alloc_sz} bytes"));
        }
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), raw_buf, bytes.len());
            if is_wal {
                // Patch SQLite format write/read version bytes (WAL=2 -> rollback=1) so SQLite's
                // memdb VFS (`xShmMap=0`) does not fail with SQLITE_CANTOPEN.
                *raw_buf.add(18) = 1;
                *raw_buf.add(19) = 1;
            }
        }
        let flags = rusqlite::ffi::SQLITE_DESERIALIZE_FREEONCLOSE
            | rusqlite::ffi::SQLITE_DESERIALIZE_READONLY;
        let rc = unsafe {
            rusqlite::ffi::sqlite3_deserialize(
                conn.handle(),
                c"main".as_ptr(),
                raw_buf,
                sz,
                sz,
                flags,
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(format!("sqlite3_deserialize failed (rc={rc})"));
        }
        Ok(Self {
            conn,
            was_wal_header: is_wal,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZNoiseMap {
    pub uid_map: HashMap<String, String>,
    pub gid_map: HashMap<String, String>,
}

type Aes256CbcDec = cbc::Decryptor<Aes256>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

const BCRYPT_PAD_PKCS1: u32 = 0x0000_0002;
const BCRYPT_RSAPUBLIC_MAGIC: u32 = 0x3141_5352; // "RSA1"

#[repr(C)]
struct BcryptRsaKeyBlob {
    magic: u32,
    bit_length: u32,
    cb_public_exp: u32,
    cb_modulus: u32,
    cb_prime1: u32,
    cb_prime2: u32,
}

#[link(name = "bcrypt")]
extern "system" {
    fn BCryptOpenAlgorithmProvider(
        ph_algorithm: *mut *mut c_void,
        psz_alg_id: *const u16,
        psz_implementation: *const u16,
        dw_flags: u32,
    ) -> i32;
    fn BCryptCloseAlgorithmProvider(h_algorithm: *mut c_void, dw_flags: u32) -> i32;
    fn BCryptGenerateKeyPair(
        h_algorithm: *mut c_void,
        ph_key: *mut *mut c_void,
        dw_length: u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptFinalizeKeyPair(h_key: *mut c_void, dw_flags: u32) -> i32;
    fn BCryptDestroyKey(h_key: *mut c_void) -> i32;
    fn BCryptExportKey(
        h_key: *mut c_void,
        h_export_key: *mut c_void,
        psz_blob_type: *const u16,
        pb_output: *mut u8,
        cb_output: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> i32;
    fn BCryptDecrypt(
        h_key: *mut c_void,
        pb_input: *const u8,
        cb_input: u32,
        p_padding_info: *const c_void,
        pb_iv: *mut u8,
        cb_iv: u32,
        pb_output: *mut u8,
        cb_output: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> i32;
    #[cfg(test)]
    fn BCryptEncrypt(
        h_key: *mut c_void,
        pb_input: *const u8,
        cb_input: u32,
        p_padding_info: *const c_void,
        pb_iv: *mut u8,
        cb_iv: u32,
        pb_output: *mut u8,
        cb_output: u32,
        pcb_result: *mut u32,
        dw_flags: u32,
    ) -> i32;
}

/// Windows CNG RSA-2048 ephemeral keypair for `/api/message/pull_mobile_msg`.
pub struct RsaSyncKeyPair {
    alg_handle: *mut c_void,
    key_handle: *mut c_void,
    pub public_key_spki_b64: String,
}

// Soundness: BCrypt handles are immutable after `BCryptFinalizeKeyPair`, `BCryptDecrypt` does not
// mutate the finalized key object, and `Drop` runs exactly once when the final `Arc` owner drops.
unsafe impl Send for RsaSyncKeyPair {}
unsafe impl Sync for RsaSyncKeyPair {}

impl Drop for RsaSyncKeyPair {
    fn drop(&mut self) {
        unsafe {
            if !self.key_handle.is_null() {
                let _ = BCryptDestroyKey(self.key_handle);
                self.key_handle = ptr::null_mut();
            }
            if !self.alg_handle.is_null() {
                let _ = BCryptCloseAlgorithmProvider(self.alg_handle, 0);
                self.alg_handle = ptr::null_mut();
            }
        }
    }
}

fn utf16_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn encode_der_length(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let mut tmp = Vec::new();
        let mut v = len;
        while v > 0 {
            tmp.push((v & 0xff) as u8);
            v >>= 8;
        }
        tmp.reverse();
        out.push(0x80 | (tmp.len() as u8));
        out.extend_from_slice(&tmp);
    }
}

fn encode_der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + content.len());
    out.push(tag);
    encode_der_length(content.len(), &mut out);
    out.extend_from_slice(content);
    out
}

fn encode_der_integer(be: &[u8]) -> Vec<u8> {
    let trimmed = match be.iter().position(|&b| b != 0) {
        Some(idx) => &be[idx..],
        None => &[0u8][..],
    };
    let mut content = Vec::with_capacity(trimmed.len() + 1);
    if trimmed[0] & 0x80 != 0 {
        content.push(0x00);
    }
    content.extend_from_slice(trimmed);
    encode_der_tlv(0x02, &content)
}

/// Encodes big-endian RSA `(modulus, exponent)` into X.509 `SubjectPublicKeyInfo` DER,
/// matching Node `crypto.generateKeyPairSync("rsa", { publicKeyEncoding: { type: "spki", format: "der" } })`.
pub fn encode_der_spki_from_rsa_components(modulus_be: &[u8], exponent_be: &[u8]) -> Vec<u8> {
    let mut rsa_seq_body = encode_der_integer(modulus_be);
    rsa_seq_body.extend_from_slice(&encode_der_integer(exponent_be));
    let rsa_pub_der = encode_der_tlv(0x30, &rsa_seq_body);

    let mut bit_str_content = Vec::with_capacity(1 + rsa_pub_der.len());
    bit_str_content.push(0x00); // unused bits = 0
    bit_str_content.extend_from_slice(&rsa_pub_der);
    let bit_string = encode_der_tlv(0x03, &bit_str_content);

    // AlgorithmIdentifier: SEQUENCE { OID 1.2.840.113549.1.1.1 (rsaEncryption), NULL }
    const RSA_ALG_ID: &[u8] = &[
        0x30, 0x0D, 0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let mut spki_body = Vec::with_capacity(RSA_ALG_ID.len() + bit_string.len());
    spki_body.extend_from_slice(RSA_ALG_ID);
    spki_body.extend_from_slice(&bit_string);
    encode_der_tlv(0x30, &spki_body)
}

impl RsaSyncKeyPair {
    pub fn generate() -> Result<Self, String> {
        let alg_w = utf16_z("RSA");
        let blob_w = utf16_z("RSAPUBLICBLOB");

        let mut alg_handle: *mut c_void = ptr::null_mut();
        let st = unsafe { BCryptOpenAlgorithmProvider(&mut alg_handle, alg_w.as_ptr(), ptr::null(), 0) };
        if st < 0 || alg_handle.is_null() {
            return Err(format!("BCryptOpenAlgorithmProvider failed: 0x{st:08x}"));
        }

        let mut key_handle: *mut c_void = ptr::null_mut();
        let st = unsafe { BCryptGenerateKeyPair(alg_handle, &mut key_handle, 2048, 0) };
        if st < 0 || key_handle.is_null() {
            unsafe {
                let _ = BCryptCloseAlgorithmProvider(alg_handle, 0);
            }
            return Err(format!("BCryptGenerateKeyPair failed: 0x{st:08x}"));
        }

        let mut pair = Self {
            alg_handle,
            key_handle,
            public_key_spki_b64: String::new(),
        };

        let st = unsafe { BCryptFinalizeKeyPair(pair.key_handle, 0) };
        if st < 0 {
            return Err(format!("BCryptFinalizeKeyPair failed: 0x{st:08x}"));
        }

        let mut cb_blob = 0u32;
        let st = unsafe {
            BCryptExportKey(
                pair.key_handle,
                ptr::null_mut(),
                blob_w.as_ptr(),
                ptr::null_mut(),
                0,
                &mut cb_blob,
                0,
            )
        };
        if st < 0 || cb_blob < std::mem::size_of::<BcryptRsaKeyBlob>() as u32 {
            return Err(format!("BCryptExportKey size query failed: 0x{st:08x}"));
        }

        let mut blob = vec![0u8; cb_blob as usize];
        let mut cb_written = 0u32;
        let st = unsafe {
            BCryptExportKey(
                pair.key_handle,
                ptr::null_mut(),
                blob_w.as_ptr(),
                blob.as_mut_ptr(),
                cb_blob,
                &mut cb_written,
                0,
            )
        };
        if st < 0 {
            return Err(format!("BCryptExportKey failed: 0x{st:08x}"));
        }
        blob.truncate(cb_written as usize);

        if blob.len() < std::mem::size_of::<BcryptRsaKeyBlob>() {
            return Err("RSAPUBLICBLOB truncated".to_string());
        }
        let hdr = unsafe { ptr::read_unaligned(blob.as_ptr() as *const BcryptRsaKeyBlob) };
        if hdr.magic != BCRYPT_RSAPUBLIC_MAGIC {
            return Err(format!("Unexpected RSA blob magic: 0x{:08x}", hdr.magic));
        }

        let hdr_sz = std::mem::size_of::<BcryptRsaKeyBlob>();
        let exp_end = hdr_sz
            .checked_add(hdr.cb_public_exp as usize)
            .ok_or("RSA exponent overflow")?;
        let mod_end = exp_end
            .checked_add(hdr.cb_modulus as usize)
            .ok_or("RSA modulus overflow")?;
        if mod_end > blob.len() {
            return Err("RSAPUBLICBLOB payload exceeds buffer".to_string());
        }

        let exp_be = &blob[hdr_sz..exp_end];
        let mod_be = &blob[exp_end..mod_end];
        let spki_der = encode_der_spki_from_rsa_components(mod_be, exp_be);
        pair.public_key_spki_b64 = B64.encode(&spki_der);
        Ok(pair)
    }

    pub fn decrypt_pkcs1(&self, encrypted_b64: &str) -> Result<Vec<u8>, String> {
        let ct = B64
            .decode(encrypted_b64.trim())
            .map_err(|e| format!("encrypted_key base64 decode: {e}"))?;
        if ct.is_empty() {
            return Err("Empty encrypted_key".to_string());
        }
        let ct_len = u32::try_from(ct.len())
            .map_err(|_| "encrypted_key exceeds u32 length".to_string())?;

        let mut cb_out = 0u32;
        let st = unsafe {
            BCryptDecrypt(
                self.key_handle,
                ct.as_ptr(),
                ct_len,
                ptr::null(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                &mut cb_out,
                BCRYPT_PAD_PKCS1,
            )
        };
        if st < 0 || cb_out == 0 {
            return Err(format!("BCryptDecrypt size query failed: 0x{st:08x}"));
        }

        let mut pt = vec![0u8; cb_out as usize];
        let mut cb_res = 0u32;
        let st = unsafe {
            BCryptDecrypt(
                self.key_handle,
                ct.as_ptr(),
                ct_len,
                ptr::null(),
                ptr::null_mut(),
                0,
                pt.as_mut_ptr(),
                cb_out,
                &mut cb_res,
                BCRYPT_PAD_PKCS1,
            )
        };
        if st < 0 {
            return Err(format!("BCryptDecrypt failed: 0x{st:08x}"));
        }
        pt.truncate(cb_res as usize);
        Ok(pt)
    }
}

/// Standard 32-bit xxHash (little-endian 4-byte lanes), matching `db-cross-v4-native.node`.
pub fn xxhash32(data: &[u8], seed: u32) -> u32 {
    const P1: u32 = 0x9E37_79B1;
    const P2: u32 = 0x85EB_CA77;
    const P3: u32 = 0xC2B2_AE3D;
    const P4: u32 = 0x27D4_EB2F;
    const P5: u32 = 0x1656_67B1;

    let mut i = 0usize;
    let mut h32: u32 = if data.len() >= 16 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);

        while i + 16 <= data.len() {
            for (v, off) in [(&mut v1, 0), (&mut v2, 4), (&mut v3, 8), (&mut v4, 12)] {
                let lane = u32::from_le_bytes([
                    data[i + off],
                    data[i + off + 1],
                    data[i + off + 2],
                    data[i + off + 3],
                ]);
                *v = v.wrapping_add(lane.wrapping_mul(P2));
                *v = v.rotate_left(13);
                *v = v.wrapping_mul(P1);
            }
            i += 16;
        }
        v1.rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18))
    } else {
        seed.wrapping_add(P5)
    };

    h32 = h32.wrapping_add(data.len() as u32);
    while i + 4 <= data.len() {
        let lane = u32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        h32 = h32.wrapping_add(lane.wrapping_mul(P3));
        h32 = h32.rotate_left(17).wrapping_mul(P4);
        i += 4;
    }
    while i < data.len() {
        h32 = h32.wrapping_add((data[i] as u32).wrapping_mul(P5));
        h32 = h32.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }

    h32 ^= h32 >> 15;
    h32 = h32.wrapping_mul(P2);
    h32 ^= h32 >> 13;
    h32 = h32.wrapping_mul(P3);
    h32 ^= h32 >> 16;
    h32
}

/// Decrypts & extracts Format-1 CrossDB archives (`db_format == 1`).
///
/// Format verified from `db-cross-v4-native.node`:
/// 1. `key32 = zero_pad_32(HEX_UPPER(raw_aes_key_bytes)[..32])`
/// 2. AES-256-CBC with zero IV reset on every 65,536-byte (`0x10000`) chunk independently
/// 3. Header: `"ZDB4.0"` + `total_len: u32 BE` + `xxhash32: u32 BE`
/// 4. TOC (`14..`): `nfile: u32 BE` + `nfile * (name_len: u32 BE + name_utf8 + file_size: u32 BE)`
/// 5. Payload (`header_end..total_len`): concatenated XZ streams sliced into `(name, file_size)` files.
pub fn decrypt_and_extract_v2(
    encrypted: &[u8],
    raw_aes_key_bytes: &[u8],
) -> Result<Vec<(String, Vec<u8>)>, String> {
    if encrypted.len() < 16 {
        return Err("Encrypted V2 backup too short".to_string());
    }
    let hex_upper = hex::encode_upper(raw_aes_key_bytes);
    let mut key32 = [0u8; 32];
    let n = hex_upper.len().min(32);
    key32[..n].copy_from_slice(&hex_upper.as_bytes()[..n]);

    // Decrypt in-place per 65,536-byte chunk without allocating extra per-chunk staging buffers.
    let mut decrypted = encrypted.to_vec();
    for chunk in decrypted.chunks_mut(65_536) {
        let full_len = (chunk.len() / 16) * 16;
        if full_len > 0 {
            let iv = [0u8; 16];
            let mut dec = Aes256CbcDec::new(
                GenericArray::from_slice(&key32),
                GenericArray::from_slice(&iv),
            );
            for block in chunk[..full_len].as_chunks_mut::<16>().0 {
                dec.decrypt_block_mut(GenericArray::from_mut_slice(block));
            }
        }
    }

    if decrypted.len() < 18 || &decrypted[..6] != b"ZDB4.0" {
        return Err("invalid signature (expected ZDB4.0)".to_string());
    }
    let total_len = u32::from_be_bytes([decrypted[6], decrypted[7], decrypted[8], decrypted[9]]) as usize;
    if total_len < 14 || total_len > decrypted.len() {
        return Err(format!(
            "invalid hash data length: total_len={total_len}, dec_len={}",
            decrypted.len()
        ));
    }
    let expected_hash =
        u32::from_be_bytes([decrypted[10], decrypted[11], decrypted[12], decrypted[13]]);
    let actual_hash = xxhash32(&decrypted[14..total_len], 0);
    if actual_hash != expected_hash {
        return Err(format!(
            "checksum mismatch (expected=0x{expected_hash:08x}, actual=0x{actual_hash:08x})"
        ));
    }

    let mut pos = 14usize;
    if pos + 4 > total_len {
        return Err("EOF reading file count".to_string());
    }
    let nfile = u32::from_be_bytes([
        decrypted[pos],
        decrypted[pos + 1],
        decrypted[pos + 2],
        decrypted[pos + 3],
    ]) as usize;
    pos += 4;
    if nfile > MAX_V2_FILES {
        return Err(format!("invalid V2 file count: {nfile} (> {MAX_V2_FILES})"));
    }

    let mut toc: Vec<(String, usize)> = Vec::with_capacity(nfile);
    let mut expected_uncompressed_total = 0usize;
    for _ in 0..nfile {
        if pos + 4 > total_len {
            return Err("EOF reading filename length".to_string());
        }
        let name_len = u32::from_be_bytes([
            decrypted[pos],
            decrypted[pos + 1],
            decrypted[pos + 2],
            decrypted[pos + 3],
        ]) as usize;
        pos += 4;
        let entry_end = pos.checked_add(name_len).and_then(|v| v.checked_add(4));
        if name_len > MAX_V2_FILENAME_BYTES || entry_end.is_none_or(|end| end > total_len) {
            return Err(format!("invalid V2 header name_len={name_len}"));
        }
        let name = String::from_utf8_lossy(&decrypted[pos..pos + name_len])
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_string();
        pos += name_len;
        let file_size = u32::from_be_bytes([
            decrypted[pos],
            decrypted[pos + 1],
            decrypted[pos + 2],
            decrypted[pos + 3],
        ]) as usize;
        pos += 4;
        if file_size > MAX_DECOMPRESSED_BYTES {
            return Err(format!("invalid V2 file size: {file_size} (> {MAX_DECOMPRESSED_BYTES})"));
        }
        expected_uncompressed_total = expected_uncompressed_total
            .checked_add(file_size)
            .ok_or("uncompressed total overflow")?;
        if expected_uncompressed_total > MAX_DECOMPRESSED_BYTES {
            return Err(format!(
                "V2 total uncompressed size {expected_uncompressed_total} exceeds {MAX_DECOMPRESSED_BYTES} limit"
            ));
        }
        toc.push((name, file_size));
    }

    if expected_uncompressed_total == 0 {
        return Ok(toc.into_iter().map(|(name, _)| (name, Vec::new())).collect());
    }

    // Stream XZ decompression directly into per-file output buffers (no intermediate full-archive
    // copy, cutting peak extraction RAM in half).
    let expected_files = toc.len();
    let writer = {
        let mut compressed = &decrypted[pos..total_len];
        let mut writer = TocFileWriter::new(toc, MAX_DECOMPRESSED_BYTES);
        while !compressed.is_empty() && writer.total_written < expected_uncompressed_total {
            // XZ spec section 2.2 allows 4-byte NUL stream padding between concatenated streams.
            while compressed.len() >= 4 && compressed[..4] == [0, 0, 0, 0] {
                compressed = &compressed[4..];
            }
            if compressed.is_empty() {
                break;
            }
            let before_in = compressed.len();
            let before_out = writer.total_written;
            match lzma_rs::xz_decompress(&mut compressed, &mut writer) {
                Ok(()) => {}
                Err(lzma_rs::error::Error::XzError(ref msg))
                    if msg == "Unexpected data after last XZ block"
                        && compressed.len() < before_in
                        && writer.total_written >= before_out =>
                {
                    // Single-stream lzma-rs decoder verified footer CRC + YZ magic and left
                    // remaining concatenated XZ streams / 4-byte NUL padding in `compressed`.
                }
                Err(e) => return Err(format!("XZ decompress fail: {e}")),
            }
            if compressed.len() >= before_in && writer.total_written <= before_out {
                return Err("XZ decompress stalled without making progress".to_string());
            }
        }
        writer
    };
    drop(decrypted);

    if writer.total_written < expected_uncompressed_total || writer.files.len() < expected_files {
        return Err(format!(
            "Decompressed stream truncated: got {}, expected {}",
            writer.total_written, expected_uncompressed_total
        ));
    }
    Ok(writer.files)
}

/// Decrypts & extracts Format-0 CrossDB archives (`db_format == 0`).
///
/// Format verified from `db-cross-v4-native.node` (`0x18002d42e`, `0x180034660`, `0x18003495f`):
/// 1. Node passes `password_b64 = B64(raw_aes_key_bytes)`
/// 2. `md5_hex = MD5(password_b64)` lowercase hex (32 ASCII bytes)
/// 3. Header: `[4B skip][64B md5_xor][16B iv][ciphertext...][1B last_block_len]`
///    where `iv = 68..84`, `ct = 84..`. When `ct.len() % 16 == 1`, the final byte is `last_len & 0x0F`
///    (0 meaning 16 valid bytes in the final 16-byte AES-128-CBC block).
/// 4. If `ct.len() % 16 == 0`, raw LZMA decompression is attempted first (preventing false-positive
///    truncation when unpadded LZMA ends with `0x01`), falling back to PKCS#7 unpadding if needed.
pub fn decrypt_and_extract_v0(
    encrypted: &[u8],
    raw_aes_key_bytes: &[u8],
) -> Result<Vec<u8>, String> {
    if encrypted.len() < 4 + 64 + 16 + 16 {
        return Err("Encrypted V0 backup too short".to_string());
    }
    let pass_b64 = B64.encode(raw_aes_key_bytes);
    let md5_hex = format!("{:x}", Md5::digest(pass_b64.as_bytes()));
    let md5_bytes = md5_hex.as_bytes();

    let key16 = &md5_bytes[..16];
    let iv = &encrypted[68..84];
    let raw_tail = &encrypted[84..];
    let (ct, trailer_last_len) = if raw_tail.len() % 16 == 1 && raw_tail.len() >= 17 {
        let last_b = raw_tail[raw_tail.len() - 1] & 0x0F;
        let keep = if last_b == 0 { 16usize } else { last_b as usize };
        (&raw_tail[..raw_tail.len() - 1], Some(keep))
    } else {
        let full_len = (raw_tail.len() / 16) * 16;
        (&raw_tail[..full_len], None)
    };
    if ct.is_empty() || ct.len() % 16 != 0 {
        return Err("Encrypted V0 ciphertext empty or unaligned".to_string());
    }

    let mut decrypted = ct.to_vec();
    let mut dec = Aes128CbcDec::new(GenericArray::from_slice(key16), GenericArray::from_slice(iv));
    for block in decrypted.as_chunks_mut::<16>().0 {
        dec.decrypt_block_mut(GenericArray::from_mut_slice(block));
    }

    let try_lzma = |slice: &[u8]| -> Result<Vec<u8>, String> {
        validate_lzma_header(slice)?;
        let mut writer = BoundedWriter {
            buf: Vec::new(),
            limit: MAX_DECOMPRESSED_BYTES,
        };
        let mut reader = Cursor::new(slice);
        lzma_rs::lzma_decompress(&mut reader, &mut writer)
            .map_err(|e| format!("V0 LZMA decompress fail: {e}"))?;
        Ok(writer.buf)
    };

    if let Some(keep_last) = trailer_last_len {
        let keep_total = decrypted.len() - 16 + keep_last;
        decrypted.truncate(keep_total);
        return try_lzma(&decrypted);
    }

    // Try raw LZMA first so an unpadded stream whose length % 16 == 0 and final byte is 0x01
    // is never corrupted by opportunistic PKCS#7 unpadding.
    match try_lzma(&decrypted) {
        Ok(buf) => Ok(buf),
        Err(raw_err) => {
            if let Some(&pad) = decrypted.last() {
                let pad_len = pad as usize;
                if (1..=16).contains(&pad_len)
                    && decrypted.len() > pad_len
                    && decrypted[decrypted.len() - pad_len..]
                        .iter()
                        .all(|&b| b == pad)
                {
                    let unpadded = &decrypted[..decrypted.len() - pad_len];
                    if let Ok(buf) = try_lzma(unpadded) {
                        return Ok(buf);
                    }
                }
            }
            Err(raw_err)
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetAttach {
    pub attach_type: String,
    pub cat_id: i32,
    pub id: i64,
    pub ext_info: String,
    pub child_number: i32,
    pub action: String,
    pub params: String,
    pub title: String,
    pub href: String,
    pub thumb: String,
    pub description: String,
    pub remains: String,
    pub zinstant_data: String,
    pub zinstant_msg: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetQuote {
    pub owner_id: i64,
    pub cli_msg_id: i64,
    pub global_msg_id: i64,
    pub cli_msg_type: i32,
    pub ts: i64,
    pub ttl: i64,
    pub msg: String,
    pub attach: String,
    pub from_d: String,
    pub quote_status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetMention {
    pub mtype: i32,
    pub uid: i64,
    pub pos: i32,
    pub len: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetProperty {
    pub size: i32,
    pub sub_type: i32,
    pub ptype: i32,
    pub ext: String,
    pub color: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetReference {
    pub rtype: i32,
    pub data: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinNetData {
    pub attachs: Vec<BinNetAttach>,
    pub quote: Option<BinNetQuote>,
    pub mentions: Vec<BinNetMention>,
    pub property: Option<BinNetProperty>,
    pub reference: Option<BinNetReference>,
}

fn iter_tlv(mut data: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 8 {
        let tag = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let len = i32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        data = &data[8..];
        if len < 0 || (len as usize) > data.len() {
            break;
        }
        let ulen = len as usize;
        out.push((tag, &data[..ulen]));
        data = &data[ulen..];
    }
    out
}

fn be_i32(b: &[u8]) -> Option<i32> {
    if b.len() >= 4 {
        let tail = &b[b.len() - 4..];
        Some(i32::from_be_bytes([tail[0], tail[1], tail[2], tail[3]]))
    } else if !b.is_empty() {
        let mut arr = [0u8; 4];
        let start = 4 - b.len();
        arr[start..].copy_from_slice(b);
        Some(i32::from_be_bytes(arr))
    } else {
        None
    }
}

fn be_i64(b: &[u8]) -> Option<i64> {
    if b.len() >= 8 {
        let tail = &b[b.len() - 8..];
        Some(i64::from_be_bytes([
            tail[0], tail[1], tail[2], tail[3], tail[4], tail[5], tail[6], tail[7],
        ]))
    } else if b.len() == 4 {
        Some(i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64)
    } else if !b.is_empty() {
        let mut arr = [0u8; 8];
        let start = 8 - b.len();
        arr[start..].copy_from_slice(b);
        Some(i64::from_be_bytes(arr))
    } else {
        None
    }
}

fn be_str(b: &[u8]) -> String {
    let end = b.iter().position(|&x| x == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).to_string()
}

fn parse_binnet_attach(blob: &[u8]) -> BinNetAttach {
    let mut a = BinNetAttach::default();
    for (tag, val) in iter_tlv(blob) {
        match tag {
            40 => a.attach_type = be_str(val),
            41 => a.cat_id = be_i32(val).unwrap_or(0),
            42 => a.id = be_i64(val).unwrap_or(0),
            43 => a.ext_info = be_str(val),
            44 => a.child_number = be_i32(val).unwrap_or(0),
            45 => a.action = be_str(val),
            46 => a.params = be_str(val),
            47 => a.title = be_str(val),
            48 => a.href = be_str(val),
            49 => a.thumb = be_str(val),
            50 => a.description = be_str(val),
            66 => a.remains = be_str(val),
            67 => a.zinstant_data = be_str(val),
            68 => a.zinstant_msg = be_str(val),
            _ => {}
        }
    }
    a
}

fn parse_binnet_quote(blob: &[u8]) -> BinNetQuote {
    let mut q = BinNetQuote::default();
    for (tag, val) in iter_tlv(blob) {
        match tag {
            80 => q.owner_id = be_i64(val).unwrap_or(0),
            81 => q.cli_msg_id = be_i64(val).unwrap_or(0),
            82 => q.global_msg_id = be_i64(val).unwrap_or(0),
            83 => q.cli_msg_type = be_i32(val).unwrap_or(0),
            84 => q.ts = be_i64(val).unwrap_or(0),
            85 => q.ttl = be_i64(val).unwrap_or(0),
            86 => q.msg = be_str(val),
            87 => q.attach = be_str(val),
            88 => q.from_d = be_str(val),
            90 => q.quote_status = be_str(val),
            _ => {}
        }
    }
    q
}

fn parse_binnet_mention(blob: &[u8]) -> BinNetMention {
    let mut m = BinNetMention::default();
    for (tag, val) in iter_tlv(blob) {
        match tag {
            100 => m.mtype = be_i32(val).unwrap_or(0),
            101 => m.uid = be_i64(val).unwrap_or(0),
            102 => m.pos = be_i32(val).unwrap_or(0),
            103 => m.len = be_i32(val).unwrap_or(0),
            _ => {}
        }
    }
    m
}

/// Parses `ChatContent.BinNet` binary TLV buffer matching `db-cross-v4-native.node`.
pub fn parse_bin_net(bytes: &[u8]) -> BinNetData {
    let mut res = BinNetData::default();
    if bytes.is_empty() {
        return res;
    }
    for (tag, val) in iter_tlv(bytes) {
        match tag {
            6 => res.attachs.push(parse_binnet_attach(val)),
            7 => res.quote = Some(parse_binnet_quote(val)),
            8 => res.mentions.push(parse_binnet_mention(val)),
            5 => {
                let mut prop = BinNetProperty::default();
                for (ptag, pval) in iter_tlv(val) {
                    match ptag {
                        30 => prop.size = be_i32(pval).unwrap_or(0),
                        31 => prop.sub_type = be_i32(pval).unwrap_or(0),
                        32 => prop.ptype = be_i32(pval).unwrap_or(0),
                        33 => prop.ext = be_str(pval),
                        34 => prop.color = be_i32(pval).unwrap_or(0),
                        _ => {}
                    }
                }
                res.property = Some(prop);
            }
            11 => {
                let mut r = BinNetReference::default();
                for (rtag, rval) in iter_tlv(val) {
                    match rtag {
                        170 => r.rtype = be_i32(rval).unwrap_or(0),
                        171 => r.data = be_str(rval),
                        _ => {}
                    }
                }
                res.reference = Some(r);
            }
            _ => {}
        }
    }
    res
}

pub fn map_cross_msg_type(code: i64) -> Option<&'static str> {
    match code {
        0 | 1 => Some("webchat"),
        2 => Some("chat.doodle"),
        3 | 4 | 31 => Some("chat.photo"),
        5 | 37 => Some("chat.ecard"),
        6 => Some("chat.voice"),
        10 => Some("chat.sticker"),
        12 => Some("chat.recommended"),
        15 => Some("chat.list.action"),
        18 => Some("chat.location.new"),
        19 => Some("chat.video.msg"),
        22 => Some("share.file"),
        23 => Some("chat.gif"),
        24 => Some("chat.webcontent"),
        25 => Some("chat.video.live.msg"),
        26 => Some("group.poll"),
        27 | 28 => Some("chat.todo"),
        33 => Some("chat.delete"),
        36 => Some("chat.undo"),
        _ => None,
    }
}

fn infer_msg_type_from_binnet(bn: &BinNetData) -> Option<&'static str> {
    let att = bn.attachs.first()?;
    let at = att.attach_type.trim().to_ascii_lowercase();
    let act = att.action.trim().to_ascii_lowercase();
    if at == "sticker" || (att.id > 0 && att.cat_id > 0 && att.href.is_empty()) {
        return Some("chat.sticker");
    }
    if at.contains("doodle") {
        return Some("chat.doodle");
    }
    if at.contains("gif") {
        return Some("chat.gif");
    }
    if at.contains("photo") || at.contains("image") || at.contains("picture") {
        return Some("chat.photo");
    }
    if at.contains("video") {
        return Some("chat.video.msg");
    }
    if at.contains("voice") || at.contains("audio") {
        return Some("chat.voice");
    }
    if at.contains("file") || act.contains("file") {
        return Some("share.file");
    }
    if at.contains("location") || act.contains("location") {
        return Some("chat.location.new");
    }
    if at.contains("poll") || act.contains("poll") {
        return Some("group.poll");
    }
    if at.contains("ecard") || act.contains("ecard") {
        return Some("chat.ecard");
    }
    if at.contains("todo") || act.contains("todo") {
        return Some("chat.todo");
    }
    if at.contains("link")
        || at.contains("web")
        || act.contains("recommened")
        || act.contains("recommended")
        || act.contains("call")
        || !att.href.trim().is_empty()
    {
        return Some("chat.recommended");
    }
    None
}

#[derive(Debug, Clone)]
pub struct RawCrossMsg {
    pub owner_plain_id: String,
    pub is_group: bool,
    pub sender_plain_id: String,
    pub sender_name: String,
    pub msg_type_str: String,
    pub global_msg_id: String,
    pub cli_msg_id: String,
    pub text: String,
    pub ts_ms: i64,
    pub bin_net: Option<BinNetData>,
    pub attach_json: Option<Value>,
}

fn col_as_id_string(row: &rusqlite::Row<'_>, idx: usize) -> String {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
        Ok(rusqlite::types::ValueRef::Text(b)) => String::from_utf8_lossy(b).trim().to_string(),
        Ok(rusqlite::types::ValueRef::Real(f)) => (f as i64).to_string(),
        _ => String::new(),
    }
}

fn col_as_i64(row: &rusqlite::Row<'_>, idx: usize) -> i64 {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Integer(n)) => n,
        Ok(rusqlite::types::ValueRef::Text(b)) => {
            String::from_utf8_lossy(b).trim().parse::<i64>().unwrap_or(0)
        }
        Ok(rusqlite::types::ValueRef::Real(f)) => f as i64,
        _ => 0,
    }
}

fn col_as_text(row: &rusqlite::Row<'_>, idx: usize) -> String {
    match row.get_ref(idx) {
        Ok(rusqlite::types::ValueRef::Text(b)) => String::from_utf8_lossy(b).to_string(),
        Ok(rusqlite::types::ValueRef::Integer(n)) => n.to_string(),
        Ok(rusqlite::types::ValueRef::Real(f)) => f.to_string(),
        _ => String::new(),
    }
}

const SKIPPED_V1_MSG_TYPES: &[i64] = &[20, 21, 29, 32, 34, 35, 45, 51, 52];

#[derive(Debug, Clone, Default)]
pub struct ExtractV1Stats {
    pub total_files: usize,
    pub db_files: usize,
    pub wal_companions: usize,
    pub wal_header_patched: usize,
    pub skipped_non_db: usize,
    pub skipped_bad_name: usize,
    pub open_errors: usize,
    pub prepare_errors: usize,
    pub first_error: Option<String>,
}

fn normalized_crossdb_basename(raw: &str) -> &str {
    let clean = raw.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    clean.rsplit(['/', '\\']).next().unwrap_or(clean).trim()
}

fn parse_v1_crossdb_filename(fname: &str) -> Option<(String, bool)> {
    let lower = fname.to_ascii_lowercase();
    if !lower.ends_with(".db") {
        return None;
    }
    let stem = &fname[..fname.len() - 3];
    let stem_lower = &lower[..lower.len() - 3];
    let (is_group, plain_raw) = if stem_lower.starts_with("group_") {
        (true, &stem[6..])
    } else if stem_lower.starts_with("grp_") {
        (true, &stem[4..])
    } else if stem_lower.starts_with("user_") {
        (false, &stem[5..])
    } else if let Some(rest) = stem_lower.strip_prefix("g_") {
        let _ = rest;
        (true, &stem[2..])
    } else if let Some(rest) = stem_lower.strip_prefix("u_") {
        let _ = rest;
        (false, &stem[2..])
    } else if stem_lower.starts_with('g')
        && stem.len() > 1
        && stem[1..].chars().all(|c| c.is_ascii_digit())
    {
        (true, &stem[1..])
    } else if stem_lower.starts_with('u')
        && stem.len() > 1
        && stem[1..].chars().all(|c| c.is_ascii_digit())
    {
        (false, &stem[1..])
    } else {
        (false, stem)
    };
    let clean = plain_raw.trim();
    if clean.is_empty() || !clean.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((clean.to_string(), is_group))
}

fn quote_sql_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn find_col_ci<'a>(cols: &'a [String], candidates: &[&str]) -> Option<&'a str> {
    for &cand in candidates {
        if let Some(found) = cols.iter().find(|c| c.eq_ignore_ascii_case(cand)) {
            return Some(found.as_str());
        }
    }
    None
}

fn discover_v1_table_sql(conn: &Connection) -> Result<String, String> {
    let mut tables = Vec::new();
    {
        let mut ts = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'")
            .map_err(|e| format!("list tables: {e}"))?;
        let trows = ts
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("map tables: {e}"))?;
        for t in trows.flatten() {
            tables.push(t);
        }
    }

    // Prefer ChatContent (case-insensitive), then any table carrying message+timestamp columns.
    let mut ordered = Vec::with_capacity(tables.len());
    for t in &tables {
        if t.eq_ignore_ascii_case("ChatContent") {
            ordered.push(t.as_str());
        }
    }
    for t in &tables {
        if !t.eq_ignore_ascii_case("ChatContent") {
            ordered.push(t.as_str());
        }
    }

    for tbl in ordered {
        let mut cols = Vec::new();
        let pragma = format!("PRAGMA table_info({})", quote_sql_ident(tbl));
        if let Ok(mut ps) = conn.prepare(&pragma) {
            if let Ok(prows) = ps.query_map([], |r| r.get::<_, String>(1)) {
                for c in prows.flatten() {
                    cols.push(c);
                }
            }
        }
        let msg_col = find_col_ci(&cols, &["MsgContent", "Msg", "Content"]);
        let ts_col = find_col_ci(&cols, &["TimeStamp", "Ts", "timestamp_ms"]);
        let sender_col = find_col_ci(&cols, &["SenderId", "FromId", "uidFrom", "sender_id"]);
        let type_col = find_col_ci(&cols, &["MsgType", "Type", "msg_type"]);
        let glb_col = find_col_ci(&cols, &["GlbMsgId", "GlobalMsgId", "msgId"]);
        let cli_col = find_col_ci(&cols, &["CliMsgId", "ClientMsgId"]);
        let bin_col = find_col_ci(&cols, &["BinNet", "Attach"]);
        let status_col = find_col_ci(&cols, &["MsgStatus", "Status"]);

        let is_chat_table = tbl.eq_ignore_ascii_case("ChatContent")
            || (msg_col.is_some() && ts_col.is_some() && (cli_col.is_some() || glb_col.is_some()));
        if !is_chat_table {
            continue;
        }

        let sel_sender = sender_col.map(quote_sql_ident).unwrap_or_else(|| "''".to_string());
        let sel_type = type_col.map(quote_sql_ident).unwrap_or_else(|| "0".to_string());
        let sel_glb = glb_col.map(quote_sql_ident).unwrap_or_else(|| "NULL".to_string());
        let sel_cli = cli_col.map(quote_sql_ident).unwrap_or_else(|| "NULL".to_string());
        let sel_msg = msg_col.map(quote_sql_ident).unwrap_or_else(|| "''".to_string());
        let sel_ts = ts_col.map(quote_sql_ident).unwrap_or_else(|| "0".to_string());
        let sel_bin = bin_col.map(quote_sql_ident).unwrap_or_else(|| "NULL".to_string());

        let mut filters = Vec::new();
        if let Some(sc) = status_col {
            let qsc = quote_sql_ident(sc);
            let non_empty_payload = match (glb_col, msg_col, bin_col) {
                (Some(gc), Some(mc), Some(bc)) => format!(
                    "({qsc} = 0 AND (CAST(COALESCE({},{}) AS INTEGER) > 0 OR COALESCE({}, '') != '' OR {} IS NOT NULL))",
                    quote_sql_ident(gc),
                    "0",
                    quote_sql_ident(mc),
                    quote_sql_ident(bc)
                ),
                (Some(gc), Some(mc), None) => format!(
                    "({qsc} = 0 AND (CAST(COALESCE({},0) AS INTEGER) > 0 OR COALESCE({}, '') != ''))",
                    quote_sql_ident(gc),
                    quote_sql_ident(mc)
                ),
                _ => format!("{qsc} >= 0"),
            };
            filters.push(format!("({qsc} IS NULL OR {qsc} > 0 OR {non_empty_payload})"));
        }
        let mut id_or_payload = Vec::new();
        if let Some(cc) = cli_col {
            id_or_payload.push(format!("{} IS NOT NULL", quote_sql_ident(cc)));
        }
        if let Some(gc) = glb_col {
            id_or_payload.push(format!("{} IS NOT NULL", quote_sql_ident(gc)));
        }
        if let Some(mc) = msg_col {
            id_or_payload.push(format!("COALESCE({}, '') != ''", quote_sql_ident(mc)));
        }
        if !id_or_payload.is_empty() {
            filters.push(format!("({})", id_or_payload.join(" OR ")));
        }
        let where_clause = if filters.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filters.join(" AND "))
        };

        return Ok(format!(
            "SELECT {sel_sender}, {sel_type}, {sel_glb}, {sel_cli}, {sel_msg}, {sel_ts}, {sel_bin}
             FROM {}
             {where_clause}
             ORDER BY {sel_ts} DESC",
            quote_sql_ident(tbl)
        ));
    }

    Err(format!(
        "prepare ChatContent: no message table found (tables=[{}])",
        tables.join(",")
    ))
}

fn query_v1_chat_content(
    conn: &Connection,
    owner_plain_id: &str,
    is_group: bool,
    out: &mut Vec<RawCrossMsg>,
) -> Result<(), String> {
    let sql = discover_v1_table_sql(conn)?;
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("prepare ChatContent: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            let sender_plain_id = col_as_id_string(row, 0);
            let msg_type_code = col_as_i64(row, 1);
            let global_msg_id = col_as_id_string(row, 2);
            let cli_msg_id = col_as_id_string(row, 3);
            let text = col_as_text(row, 4);
            let ts_ms = normalize_ts_ms(col_as_i64(row, 5));
            let bin_blob: Vec<u8> = match row.get_ref(6) {
                Ok(rusqlite::types::ValueRef::Blob(b)) => b.to_vec(),
                _ => Vec::new(),
            };
            Ok((
                sender_plain_id,
                msg_type_code,
                global_msg_id,
                cli_msg_id,
                text,
                ts_ms,
                bin_blob,
            ))
        })
        .map_err(|e| format!("query ChatContent: {e}"))?;

    for item in rows.flatten() {
        let (sender_plain_id, msg_type_code, global_msg_id, cli_msg_id, text, ts_ms, bin_blob) =
            item;
        let bin_net = if bin_blob.is_empty() {
            None
        } else {
            Some(parse_bin_net(&bin_blob))
        };
        let has_payload = !text.trim().is_empty()
            || bin_net
                .as_ref()
                .is_some_and(|b| !b.attachs.is_empty() || b.quote.is_some());

        let msg_type_str: String = if SKIPPED_V1_MSG_TYPES.contains(&msg_type_code) {
            if !has_payload {
                continue;
            }
            bin_net
                .as_ref()
                .and_then(infer_msg_type_from_binnet)
                .unwrap_or("webchat")
                .to_string()
        } else if let Some(mapped) = map_cross_msg_type(msg_type_code) {
            if msg_type_code == 1 {
                bin_net
                    .as_ref()
                    .and_then(infer_msg_type_from_binnet)
                    .unwrap_or(mapped)
                    .to_string()
            } else {
                mapped.to_string()
            }
        } else if has_payload {
            bin_net
                .as_ref()
                .and_then(infer_msg_type_from_binnet)
                .unwrap_or_else(|| {
                    if !text.trim().is_empty() {
                        "webchat"
                    } else {
                        "chat.recommended"
                    }
                })
                .to_string()
        } else {
            continue;
        };

        out.push(RawCrossMsg {
            owner_plain_id: owner_plain_id.to_string(),
            is_group,
            sender_plain_id,
            sender_name: String::new(),
            msg_type_str,
            global_msg_id,
            cli_msg_id,
            text,
            ts_ms,
            bin_net,
            attach_json: None,
        });
    }
    Ok(())
}

struct TempWalStageDir {
    path: std::path::PathBuf,
}

impl TempWalStageDir {
    fn create() -> Result<Self, String> {
        let base = crate::storage::Storage::data_dir().join("tmp_sync");
        let dir = base.join(format!("wal_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("create wal stage dir: {e}"))?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempWalStageDir {
    fn drop(&mut self) {
        for attempt in 0..5u8 {
            match std::fs::remove_dir_all(&self.path) {
                Ok(()) => break,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempt < 4 => {
                    std::thread::sleep(std::time::Duration::from_millis(25 * (attempt as u64 + 1)));
                }
                Err(_) => break,
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn process_v1_single_db(
    fname: &str,
    bytes: &[u8],
    wal_bytes_opt: Option<&[u8]>,
    shm_bytes_opt: Option<&[u8]>,
    stats: &mut ExtractV1Stats,
    all: &mut Vec<RawCrossMsg>,
) {
    let fname_lower = fname.to_ascii_lowercase();
    if !fname_lower.ends_with(".db") {
        stats.skipped_non_db += 1;
        return;
    }
    stats.db_files += 1;
    let Some((owner_plain_id, is_group)) = parse_v1_crossdb_filename(fname) else {
        stats.skipped_bad_name += 1;
        return;
    };
    if bytes.len() < 100 {
        stats.skipped_bad_name += 1;
        return;
    }

    if let Some(wal_bytes) = wal_bytes_opt {
        stats.wal_companions += 1;
        let wal_disk_name = format!("{fname}-wal");
        let shm_disk_name = format!("{fname}-shm");
        let stage = match TempWalStageDir::create() {
            Ok(s) => s,
            Err(e) => {
                stats.open_errors += 1;
                if stats.first_error.is_none() {
                    stats.first_error = Some(e);
                }
                return;
            }
        };
        let res: Result<(), (bool, String)> = (|| {
            let db_path = stage.path.join(fname);
            std::fs::write(&db_path, bytes)
                .map_err(|e| (true, format!("write db: {e}")))?;
            std::fs::write(stage.path.join(&wal_disk_name), wal_bytes)
                .map_err(|e| (true, format!("write wal: {e}")))?;
            if let Some(shm_bytes) = shm_bytes_opt {
                let _ = std::fs::write(stage.path.join(&shm_disk_name), shm_bytes);
            }
            let conn = Connection::open(&db_path)
                .map_err(|e| (true, format!("open wal db: {e}")))?;
            query_v1_chat_content(&conn, &owner_plain_id, is_group, all)
                .map_err(|e| (false, e))
        })();
        drop(stage);
        if let Err((is_open_err, e)) = res {
            if is_open_err {
                stats.open_errors += 1;
            } else {
                stats.prepare_errors += 1;
            }
            if stats.first_error.is_none() {
                stats.first_error = Some(e);
            }
        }
        return;
    }

    let mem_db = match InMemorySqlite::open_read_only(bytes) {
        Ok(db) => db,
        Err(e) => {
            stats.open_errors += 1;
            if stats.first_error.is_none() {
                stats.first_error = Some(e);
            }
            return;
        }
    };
    if mem_db.was_wal_header {
        stats.wal_header_patched += 1;
    }
    if let Err(e) = query_v1_chat_content(&mem_db.conn, &owner_plain_id, is_group, all) {
        stats.prepare_errors += 1;
        if stats.first_error.is_none() {
            stats.first_error = Some(e);
        }
    }
}

/// Extracts messages directly in-memory from Format-1 per-conversation SQLite databases (`<id>.db`, `group_<id>.db`),
/// returning both extracted rows and non-PII diagnostic counters.
#[allow(dead_code)]
pub fn extract_raw_rows_v1_with_stats(
    files: &[(String, Vec<u8>)],
) -> Result<(Vec<RawCrossMsg>, ExtractV1Stats), String> {
    let mut all = Vec::new();
    let mut stats = ExtractV1Stats::default();

    let mut sidecar_files: HashMap<String, &[u8]> = HashMap::new();
    for (raw_name, bytes) in files {
        let fname_lower = normalized_crossdb_basename(raw_name).to_ascii_lowercase();
        if (fname_lower.ends_with(".db-wal") || fname_lower.ends_with(".db-shm")) && !bytes.is_empty()
        {
            sidecar_files.insert(fname_lower, bytes.as_slice());
        }
    }

    for (raw_name, bytes) in files {
        stats.total_files += 1;
        let fname = normalized_crossdb_basename(raw_name);
        let fname_lower = fname.to_ascii_lowercase();
        let wal_opt = sidecar_files.get(&format!("{fname_lower}-wal")).copied();
        let shm_opt = sidecar_files.get(&format!("{fname_lower}-shm")).copied();
        process_v1_single_db(fname, bytes, wal_opt, shm_opt, &mut stats, &mut all);
    }
    Ok((all, stats))
}

/// Consuming variant that frees each `.db` buffer and its WAL/SHM sidecars immediately after
/// querying to keep peak RAM low.
pub fn extract_raw_rows_v1_consuming(
    files: Vec<(String, Vec<u8>)>,
) -> Result<(Vec<RawCrossMsg>, ExtractV1Stats), String> {
    let mut all = Vec::new();
    let mut stats = ExtractV1Stats::default();

    let mut sidecar_files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut db_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
    for (raw_name, bytes) in files {
        stats.total_files += 1;
        let fname = normalized_crossdb_basename(&raw_name).to_string();
        let fname_lower = fname.to_ascii_lowercase();
        if (fname_lower.ends_with(".db-wal") || fname_lower.ends_with(".db-shm")) && !bytes.is_empty()
        {
            sidecar_files.insert(fname_lower, bytes);
        } else if fname_lower.ends_with(".db") {
            db_entries.push((fname, bytes));
        } else {
            stats.skipped_non_db += 1;
        }
    }

    for (fname, bytes) in db_entries {
        let fname_lower = fname.to_ascii_lowercase();
        let wal_bytes = sidecar_files.remove(&format!("{fname_lower}-wal"));
        let shm_bytes = sidecar_files.remove(&format!("{fname_lower}-shm"));
        process_v1_single_db(
            &fname,
            &bytes,
            wal_bytes.as_deref(),
            shm_bytes.as_deref(),
            &mut stats,
            &mut all,
        );
        drop(wal_bytes);
        drop(shm_bytes);
        drop(bytes);
    }
    Ok((all, stats))
}

/// Extracts messages directly in-memory from Format-1 per-conversation SQLite databases (`<id>.db`, `group_<id>.db`).
#[cfg(test)]
pub fn extract_raw_rows_v1(files: &[(String, Vec<u8>)]) -> Result<Vec<RawCrossMsg>, String> {
    extract_raw_rows_v1_with_stats(files).map(|(rows, _)| rows)
}

fn normalize_v0_owner_id(raw: &str) -> (String, Option<bool>) {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('g') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return (rest.to_string(), Some(true));
        }
    } else if let Some(rest) = t.strip_prefix('u') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return (rest.to_string(), Some(false));
        }
    }
    (t.to_string(), None)
}

/// Extracts messages directly in-memory from Format-0 single SQLite database (`threads` + `chats` tables).
pub fn extract_raw_rows_v0(db_bytes: &[u8]) -> Result<Vec<RawCrossMsg>, String> {
    let mem_db = InMemorySqlite::open_read_only(db_bytes)?;

    let mut owner_is_group: HashMap<String, bool> = HashMap::new();
    if let Ok(mut stmt) = mem_db.conn.prepare("SELECT ownerId, ownerType FROM threads") {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((col_as_id_string(row, 0), col_as_i64(row, 1) == 1))
        }) {
            for (raw_oid, is_grp) in rows.flatten() {
                let (oid, hint) = normalize_v0_owner_id(&raw_oid);
                if !oid.is_empty() {
                    owner_is_group.insert(oid, hint.unwrap_or(is_grp));
                }
            }
        }
    }

    let mut stmt = mem_db
        .conn
        .prepare(
            "SELECT ownerId, fromId, fromName, type, globalMsgId, cliMsgId, msg, attach, ts
             FROM chats
             WHERE cliMsgId IS NOT NULL OR globalMsgId IS NOT NULL OR COALESCE(msg, '') != ''
             ORDER BY ts DESC",
        )
        .map_err(|e| format!("prepare format0 chats: {e}"))?;

    let rows = stmt
        .query_map([], |row| {
            let owner_plain_id = col_as_id_string(row, 0);
            let sender_plain_id = col_as_id_string(row, 1);
            let sender_name = col_as_text(row, 2);
            let msg_type_str = col_as_text(row, 3);
            let global_msg_id = col_as_id_string(row, 4);
            let cli_msg_id = col_as_id_string(row, 5);
            let text = col_as_text(row, 6);
            let attach_raw = col_as_text(row, 7);
            let ts_ms = normalize_ts_ms(col_as_i64(row, 8));
            Ok((
                owner_plain_id,
                sender_plain_id,
                sender_name,
                msg_type_str,
                global_msg_id,
                cli_msg_id,
                text,
                attach_raw,
                ts_ms,
            ))
        })
        .map_err(|e| format!("query format0 chats: {e}"))?;

    let mut out = Vec::new();
    for item in rows.flatten() {
        let (
            raw_owner_id,
            raw_sender_id,
            sender_name,
            raw_msg_type,
            global_msg_id,
            cli_msg_id,
            text,
            attach_raw,
            ts_ms,
        ) = item;
        let (owner_plain_id, prefix_grp) = normalize_v0_owner_id(&raw_owner_id);
        let (sender_plain_id, _) = normalize_v0_owner_id(&raw_sender_id);
        if owner_plain_id.is_empty() {
            continue;
        }
        let is_group = prefix_grp
            .or_else(|| owner_is_group.get(&owner_plain_id).copied())
            .unwrap_or(false);
        let msg_type_str = if raw_msg_type == "chat.livelocation" {
            "chat.location.new".to_string()
        } else if raw_msg_type.trim().is_empty() {
            "webchat".to_string()
        } else {
            raw_msg_type
        };
        let attach_trim = attach_raw.trim();
        let text_trim = text.trim();
        let attach_json = if attach_trim.starts_with('{') || attach_trim.starts_with('[') {
            serde_json::from_str::<Value>(attach_trim).ok()
        } else if text_trim.starts_with('{') || text_trim.starts_with('[') {
            serde_json::from_str::<Value>(text_trim).ok()
        } else {
            None
        };
        out.push(RawCrossMsg {
            owner_plain_id,
            is_group,
            sender_plain_id,
            sender_name,
            msg_type_str,
            global_msg_id,
            cli_msg_id,
            text,
            ts_ms,
            bin_net: None,
            attach_json,
        });
    }
    Ok(out)
}

fn clean_http_url(raw: &str) -> String {
    let s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '<' | '>' | ',' | ';'));
    if s.starts_with("https://") || s.starts_with("http://") {
        s.to_string()
    } else if s.starts_with("//") && s.len() > 2 {
        format!("https:{s}")
    } else {
        String::new()
    }
}

fn extract_first_http_url(raw: &str) -> String {
    for tok in raw.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\')) {
        let u = clean_http_url(tok);
        if !u.is_empty() && u.starts_with("http") {
            return u;
        }
    }
    String::new()
}

fn parse_json_obj_str(raw: &str) -> Option<Value> {
    let t = raw.trim();
    if t.starts_with('{') {
        serde_json::from_str::<Value>(t).ok()
    } else {
        None
    }
}

fn json_first_str<'a>(obj: &'a Value, keys: &[&str]) -> &'a str {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return t;
            }
        }
    }
    ""
}

fn json_first_url(obj: &Value, keys: &[&str]) -> String {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
            let u = clean_http_url(s);
            if !u.is_empty() {
                return u;
            }
        }
    }
    String::new()
}

fn json_first_image_url(obj: &Value, keys: &[&str]) -> String {
    let mut jxl_fallback = String::new();
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(|v| v.as_str()) {
            let u = clean_http_url(s);
            if !u.is_empty() && crate::url_guard::is_valid_image_url(&u) {
                if !crate::protocol::is_jxl_url(&u) {
                    return u;
                }
                if jxl_fallback.is_empty() {
                    jxl_fallback = u;
                }
            }
        }
    }
    jxl_fallback
}

fn json_val_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_photo_or_gif_type(msg_type: &str) -> bool {
    matches!(msg_type, "chat.photo" | "chat.doodle" | "chat.gif" | "photo")
        || msg_type.starts_with("chat.photo.")
}

fn is_valid_cross_id(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() || t == "0" || t == "-1" || t.eq_ignore_ascii_case("null") {
        return false;
    }
    if let Ok(n) = t.parse::<i64>() {
        return n > 0;
    }
    true
}

#[derive(Default)]
struct ResolvedAttach {
    id: i64,
    action: String,
    title: String,
    media_title: String,
    description: String,
    href: String,
    thumb: String,
    duration_ms: i64,
    file_size: u64,
    lat_lon: Option<(f64, f64)>,
}

fn resolve_attach_fields(att: &BinNetAttach, raw_text: &str, msg_type: &str) -> ResolvedAttach {
    let is_photo_gif = is_photo_or_gif_type(msg_type);
    let init_thumb = clean_http_url(&att.thumb);
    let mut out = ResolvedAttach {
        id: att.id,
        action: att.action.trim().to_string(),
        title: att.title.trim().to_string(),
        description: att.description.trim().to_string(),
        href: clean_http_url(&att.href),
        thumb: if crate::url_guard::is_valid_image_url(&init_thumb) {
            init_thumb
        } else {
            String::new()
        },
        ..Default::default()
    };

    let thumb_keys: &[&str] = if is_photo_gif {
        &["thumb", "thumbUrl", "hdThumb", "normalUrl", "coverUrl", "previewUrl", "oriUrl"]
    } else {
        &["thumb", "thumbUrl", "hdThumb", "coverUrl", "previewUrl"]
    };

    let params_json = parse_json_obj_str(&att.params);
    let ext_json = parse_json_obj_str(&att.ext_info);
    let zinst_json = parse_json_obj_str(&att.zinstant_data);
    let remains_json = parse_json_obj_str(&att.remains);
    let text_json = parse_json_obj_str(raw_text);

    for src_opt in [&params_json, &ext_json, &zinst_json, &remains_json, &text_json] {
        let Some(obj) = src_opt else { continue };
        let nested_params = obj
            .get("params")
            .and_then(|v| match v {
                Value::Object(_) => Some(v.clone()),
                Value::String(s) => parse_json_obj_str(s),
                _ => None,
            });
        for layer in [Some(obj), nested_params.as_ref()].into_iter().flatten() {
            if out.id <= 0 {
                if let Some(id) = layer
                    .get("id")
                    .or_else(|| layer.get("stickerId"))
                    .and_then(json_val_i64)
                    .filter(|&v| v > 0)
                {
                    out.id = id;
                }
            }
            if out.action.is_empty() {
                let a = json_first_str(layer, &["action"]);
                if !a.is_empty() {
                    out.action = a.to_string();
                }
            }
            if out.media_title.is_empty() {
                let mt = json_first_str(layer, &["mediaTitle"]);
                if !mt.is_empty() {
                    out.media_title = mt.to_string();
                }
            }
            if out.title.is_empty() {
                let t = json_first_str(layer, &["title", "fileName", "file_name", "mediaTitle", "name"]);
                if !t.is_empty() {
                    out.title = t.to_string();
                }
            }
            if out.description.is_empty() {
                let d = json_first_str(layer, &["description", "desc", "subTitle", "caption"]);
                if !d.is_empty() {
                    out.description = d.to_string();
                }
            }
            if out.href.is_empty() {
                out.href = json_first_url(
                    layer,
                    &["hdUrl", "oriUrl", "href", "url", "src_url", "srcUrl", "normalUrl", "link", "redirectUrl"],
                );
            }
            if out.thumb.is_empty() || crate::protocol::is_jxl_url(&out.thumb) {
                let cand = json_first_image_url(layer, thumb_keys);
                if !cand.is_empty()
                    && (out.thumb.is_empty()
                        || (crate::protocol::is_jxl_url(&out.thumb) && !crate::protocol::is_jxl_url(&cand)))
                {
                    out.thumb = cand;
                }
            }
            if out.duration_ms <= 0 {
                if let Some(d) = layer.get("duration").and_then(json_val_i64).filter(|&v| v > 0) {
                    out.duration_ms = d;
                }
            }
            if out.file_size == 0 {
                if let Some(sz) = layer
                    .get("fileSize")
                    .or_else(|| layer.get("size"))
                    .or_else(|| layer.get("totalSize"))
                    .and_then(json_val_i64)
                    .filter(|&v| v > 0)
                {
                    out.file_size = sz as u64;
                }
            }
            if out.lat_lon.is_none() {
                out.lat_lon = crate::storage::extract_json_lat_lon(layer);
            }
        }
    }

    if out.href.is_empty() {
        for raw_blob in [&att.params, &att.ext_info, &att.remains, &att.zinstant_data] {
            let u = extract_first_http_url(raw_blob);
            if !u.is_empty() {
                out.href = u;
                break;
            }
        }
    }

    if !out.thumb.is_empty()
        && !crate::storage::is_valid_thumb_url_for_msg(msg_type, &out.thumb, &out.href)
    {
        out.thumb.clear();
    }

    out
}

fn attach_from_json(att: &Value, msg_type: &str) -> BinNetAttach {
    let params_str = match att.get("params") {
        Some(Value::String(s)) => s.clone(),
        Some(other @ Value::Object(_)) => other.to_string(),
        _ => String::new(),
    };
    let thumb_keys: &[&str] = if is_photo_or_gif_type(msg_type) {
        &["thumb", "thumbUrl", "hdThumb", "normalUrl", "coverUrl", "previewUrl", "oriUrl"]
    } else {
        &["thumb", "thumbUrl", "hdThumb", "coverUrl", "previewUrl"]
    };
    BinNetAttach {
        attach_type: att.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        cat_id: att.get("catId").and_then(json_val_i64).unwrap_or(0) as i32,
        id: att
            .get("id")
            .or_else(|| att.get("stickerId"))
            .and_then(json_val_i64)
            .unwrap_or(0),
        ext_info: att.to_string(),
        action: att.get("action").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        params: params_str,
        title: json_first_str(att, &["title", "fileName", "file_name"]).to_string(),
        href: json_first_url(att, &["hdUrl", "oriUrl", "href", "url", "src_url", "normalUrl"]),
        thumb: json_first_image_url(att, thumb_keys),
        description: json_first_str(att, &["description", "desc"]).to_string(),
        ..Default::default()
    }
}

fn clean_quote_body(raw_msg: &str, raw_attach: &str) -> String {
    let qmsg = raw_msg.trim();
    if !qmsg.is_empty() {
        if qmsg.starts_with('{') {
            if let Some(obj) = parse_json_obj_str(qmsg) {
                let nested_params = obj.get("params").and_then(|v| match v {
                    Value::Object(_) => Some(v.clone()),
                    Value::String(s) => parse_json_obj_str(s),
                    _ => None,
                });
                for layer in [Some(&obj), nested_params.as_ref()].into_iter().flatten() {
                    let t = json_first_str(
                        layer,
                        &[
                            "title",
                            "msg",
                            "text",
                            "description",
                            "desc",
                            "fileName",
                            "file_name",
                            "href",
                        ],
                    );
                    if !t.is_empty() && !t.starts_with('{') {
                        return t.to_string();
                    }
                }
                return "[Đính kèm]".to_string();
            }
        }
        return qmsg.to_string();
    }
    let qatt = raw_attach.trim();
    if !qatt.is_empty() {
        if let Some(qatt_json) = parse_json_obj_str(qatt) {
            let qt = json_first_str(
                &qatt_json,
                &["title", "description", "fileName", "file_name", "href"],
            );
            if !qt.is_empty() && !qt.starts_with('{') {
                return qt.to_string();
            }
        }
        return "[Đính kèm]".to_string();
    }
    String::new()
}

fn cross_row_fingerprint(conv_id: &str, sender_id: &str, raw: &RawCrossMsg, att_idx: usize) -> u64 {
    // Deterministic 64-bit FNV-1a over distinguishing row fields so chunked conversion calls
    // never collide on per-chunk index counters.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0100_0000_01b3);
    };
    mix(conv_id.as_bytes());
    mix(sender_id.as_bytes());
    mix(&raw.ts_ms.to_le_bytes());
    mix(raw.msg_type_str.as_bytes());
    mix(raw.global_msg_id.trim().as_bytes());
    mix(raw.cli_msg_id.trim().as_bytes());
    mix(raw.text.as_bytes());
    mix(&(att_idx as u64).to_le_bytes());
    if let Some(bn) = &raw.bin_net {
        for att in &bn.attachs {
            mix(att.attach_type.as_bytes());
            mix(&att.id.to_le_bytes());
            mix(att.href.as_bytes());
            mix(att.thumb.as_bytes());
            mix(att.title.as_bytes());
            mix(att.params.as_bytes());
        }
        if let Some(q) = &bn.quote {
            mix(&q.global_msg_id.to_le_bytes());
            mix(&q.cli_msg_id.to_le_bytes());
            mix(q.msg.as_bytes());
        }
    }
    if let Some(aj) = &raw.attach_json {
        mix(aj.to_string().as_bytes());
    }
    h
}

pub struct ConvertedCrossResult {
    pub messages: Vec<ChatMessage>,
    pub sticker_refs: Vec<(String, String, i64)>,
    pub unknown_sender_uids: Vec<String>,
    pub unmapped_conv_fallback_msgs: usize,
}

/// Converts raw mobile CrossDB rows into LVZ `ChatMessage` rows using namespace-separated `/api/znoise` mappings.
pub fn convert_cross_msgs_to_chat_messages(
    raw_msgs: &[RawCrossMsg],
    raw_self_uid: &str,
    self_noise_uid: &str,
    self_display_name: &str,
    noise_map: &ZNoiseMap,
) -> ConvertedCrossResult {
    let mut messages = Vec::with_capacity(raw_msgs.len());
    let mut sticker_refs = Vec::new();
    let mut unknown_senders = HashSet::new();
    let mut used_keys: HashSet<(String, String)> = HashSet::with_capacity(raw_msgs.len());
    let mut unmapped_conv_fallback_msgs = 0usize;
    let norm_self_uid = normalize_v0_owner_id(raw_self_uid).0;

    for raw in raw_msgs {
        let oid_clean = raw.owner_plain_id.trim();
        if oid_clean.is_empty() || oid_clean == "0" {
            continue;
        }
        let conv_lookup = if raw.is_group {
            &noise_map.gid_map
        } else {
            &noise_map.uid_map
        };
        let conv_id = if let Some(mapped) = conv_lookup.get(oid_clean) {
            mapped.clone()
        } else {
            unmapped_conv_fallback_msgs += 1;
            if raw.is_group {
                if oid_clean.starts_with('g') {
                    oid_clean.to_string()
                } else {
                    format!("g{oid_clean}")
                }
            } else {
                oid_clean.to_string()
            }
        };

        let sender_plain = normalize_v0_owner_id(&raw.sender_plain_id).0;
        let is_self = (!norm_self_uid.is_empty() && sender_plain == norm_self_uid)
            || sender_plain == "0";
        let sender_id = if is_self {
            self_noise_uid.to_string()
        } else {
            noise_map
                .uid_map
                .get(&sender_plain)
                .cloned()
                .unwrap_or_else(|| sender_plain.clone())
        };
        if !is_self && !sender_id.is_empty() && sender_id != sender_plain {
            unknown_senders.insert(sender_id.clone());
        }

        let sender_name = if is_self {
            self_display_name.to_string()
        } else {
            raw.sender_name.clone()
        };

        let has_valid_global = is_valid_cross_id(&raw.global_msg_id);
        let base_msg_id = if has_valid_global {
            raw.global_msg_id.trim().to_string()
        } else if is_valid_cross_id(&raw.cli_msg_id) {
            raw.cli_msg_id.trim().to_string()
        } else {
            let fp = cross_row_fingerprint(&conv_id, &sender_id, raw, 0);
            format!("mb-{}-{fp:016x}", raw.ts_ms)
        };
        let cli_msg_id = if is_valid_cross_id(&raw.cli_msg_id) {
            raw.cli_msg_id.trim().to_string()
        } else {
            base_msg_id.clone()
        };

        let mut quote_preview = String::new();
        let mut attach_list: Vec<BinNetAttach> = Vec::new();
        if let Some(bn) = &raw.bin_net {
            attach_list.extend(bn.attachs.iter().cloned());
            if let Some(q) = &bn.quote {
                let qbody = clean_quote_body(&q.msg, &q.attach);
                if !qbody.is_empty() {
                    let who = if !q.from_d.trim().is_empty() {
                        q.from_d.trim()
                    } else {
                        "Trả lời"
                    };
                    quote_preview = format!("{who}: {qbody}");
                }
            }
        }
        if attach_list.is_empty() {
            if let Some(aj) = &raw.attach_json {
                if let Some(q) = aj.get("quote") {
                    let qmsg = q.get("msg").and_then(|v| v.as_str()).unwrap_or("");
                    let qatt_str = match q.get("attach") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other @ Value::Object(_)) => other.to_string(),
                        _ => String::new(),
                    };
                    let qbody = clean_quote_body(qmsg, &qatt_str);
                    if !qbody.is_empty() {
                        let who = q
                            .get("fromD")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Trả lời");
                        quote_preview = format!("{who}: {qbody}");
                    }
                }
                if let Some(att) = aj.get("attach") {
                    match att {
                        Value::Array(arr) => {
                            for item in arr {
                                if item.is_object() {
                                    attach_list.push(attach_from_json(item, &raw.msg_type_str));
                                }
                            }
                        }
                        Value::String(s) => {
                            let st = s.trim();
                            if st.starts_with('[') {
                                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(st) {
                                    for item in arr {
                                        if item.is_object() {
                                            attach_list
                                                .push(attach_from_json(&item, &raw.msg_type_str));
                                        }
                                    }
                                }
                            } else if let Some(obj) = parse_json_obj_str(st) {
                                attach_list.push(attach_from_json(&obj, &raw.msg_type_str));
                            }
                        }
                        Value::Object(_) => {
                            attach_list.push(attach_from_json(att, &raw.msg_type_str));
                        }
                        _ => {}
                    }
                } else if let Value::Array(arr) = aj {
                    for item in arr {
                        if item.is_object() {
                            attach_list.push(attach_from_json(item, &raw.msg_type_str));
                        }
                    }
                } else if aj.get("href").is_some()
                    || aj.get("oriUrl").is_some()
                    || aj.get("hdUrl").is_some()
                    || aj.get("thumb").is_some()
                    || aj.get("title").is_some()
                    || aj.get("lat").is_some()
                    || aj.get("latitude").is_some()
                    || aj.get("location").is_some()
                    || aj.get("geo").is_some()
                    || aj.get("params").is_some()
                    || aj.get("id").is_some()
                {
                    attach_list.push(attach_from_json(aj, &raw.msg_type_str));
                }
            } else if raw.text.trim().starts_with('{') {
                if let Some(tj) = parse_json_obj_str(&raw.text) {
                    attach_list.push(attach_from_json(&tj, &raw.msg_type_str));
                }
            }
        }

        let raw_text_is_json = raw.text.trim().starts_with('{') || raw.text.trim().starts_with('[');
        let plain_caption = if raw_text_is_json {
            ""
        } else {
            raw.text.trim()
        };
        let expand_multi = matches!(
            raw.msg_type_str.as_str(),
            "chat.photo"
                | "chat.doodle"
                | "chat.gif"
                | "chat.video.msg"
                | "chat.video.live.msg"
                | "share.file"
                | "chat.file"
        ) && attach_list.len() > 1;

        let att_slots: Vec<Option<BinNetAttach>> = if expand_multi {
            attach_list.into_iter().map(Some).collect()
        } else {
            vec![attach_list.into_iter().next()]
        };

        for (att_idx, attach_opt) in att_slots.into_iter().enumerate() {
            let mut msg_id = if att_idx == 0 {
                base_msg_id.clone()
            } else {
                format!("{base_msg_id}#att{att_idx}")
            };
            if !used_keys.insert((conv_id.clone(), msg_id.clone())) {
                let fp = cross_row_fingerprint(&conv_id, &sender_id, raw, att_idx);
                let tag = if has_valid_global && att_idx == 0 {
                    'd'
                } else {
                    'r'
                };
                let mut disambig = format!("{msg_id}-{tag}{fp:08x}");
                let mut seq = 1u32;
                while !used_keys.insert((conv_id.clone(), disambig.clone())) {
                    disambig = format!("{msg_id}-{tag}{fp:08x}-{seq}");
                    seq = seq.saturating_add(1);
                }
                msg_id = disambig;
            }
            let row_cli_id = if att_idx == 0 {
                cli_msg_id.clone()
            } else {
                String::new()
            };

            let resolved = attach_opt
                .as_ref()
                .map(|att| resolve_attach_fields(att, &raw.text, &raw.msg_type_str));

            let mut thumb_url = String::new();
            let mut file_url = String::new();
            let mut msg_type = raw.msg_type_str.clone();
            let content = match msg_type.as_str() {
                "webchat" => {
                    if !raw.text.trim().is_empty() && !raw_text_is_json {
                        let u = extract_first_http_url(&raw.text);
                        if !u.is_empty() {
                            file_url = u;
                        }
                        raw.text.clone()
                    } else if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        if !r.title.is_empty() {
                            r.title.clone()
                        } else if !r.description.is_empty() {
                            r.description.clone()
                        } else if !file_url.is_empty() {
                            file_url.clone()
                        } else {
                            raw.text.clone()
                        }
                    } else {
                        raw.text.clone()
                    }
                }
                "chat.sticker" => {
                    if let Some(r) = &resolved {
                        if r.id > 0 {
                            thumb_url = format!(
                                "https://zalo-api.zadn.vn/api/emoticon/sticker/webpc?eid={}&size=130",
                                r.id
                            );
                            sticker_refs.push((conv_id.clone(), msg_id.clone(), r.id));
                        } else if crate::url_guard::is_valid_image_url(&r.thumb) {
                            thumb_url = r.thumb.clone();
                        }
                    }
                    "[Sticker]".to_string()
                }
                "chat.photo" | "chat.doodle" => {
                    let mut label = String::new();
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        if thumb_url.is_empty()
                            && crate::storage::is_valid_thumb_url_for_msg(&msg_type, &file_url, &file_url)
                        {
                            thumb_url = file_url.clone();
                        }
                        if file_url.is_empty() {
                            file_url = thumb_url.clone();
                        }
                        label = if !r.title.is_empty() {
                            r.title.clone()
                        } else {
                            r.description.clone()
                        };
                    }
                    if file_url.is_empty() && !plain_caption.is_empty() {
                        let u = extract_first_http_url(plain_caption);
                        if !u.is_empty() {
                            file_url = u.clone();
                            if thumb_url.is_empty()
                                && crate::storage::is_valid_thumb_url_for_msg(&msg_type, &u, &u)
                            {
                                thumb_url = u;
                            }
                        }
                    }
                    if !plain_caption.is_empty() && plain_caption != label {
                        if label.is_empty() {
                            label = plain_caption.to_string();
                        } else {
                            label = format!("{label} — {plain_caption}");
                        }
                    }
                    if label.is_empty() {
                        "[Hình ảnh]".to_string()
                    } else {
                        format!("[Hình ảnh] {label}")
                    }
                }
                "share.file" | "chat.file" => {
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        let title = if !r.title.is_empty() {
                            r.title.as_str()
                        } else {
                            plain_caption
                        };
                        let size_lbl = crate::protocol::format_file_size(r.file_size);
                        match (title.is_empty(), size_lbl.is_empty()) {
                            (false, false) => format!("[File] {title} ({size_lbl})"),
                            (false, true) => format!("[File] {title}"),
                            (true, false) => format!("[File đính kèm] ({size_lbl})"),
                            (true, true) => "[File đính kèm]".to_string(),
                        }
                    } else if !plain_caption.is_empty() {
                        format!("[File] {plain_caption}")
                    } else {
                        "[File đính kèm]".to_string()
                    }
                }
                "chat.video.msg" | "chat.video.live.msg" => {
                    let mut head = "[Video]".to_string();
                    let mut label = String::new();
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        if file_url.is_empty() {
                            file_url = thumb_url.clone();
                        }
                        let dur = crate::protocol::format_duration_ms(r.duration_ms);
                        if !dur.is_empty() {
                            head = format!("[Video • {dur}]");
                        }
                        label = if !r.title.is_empty() {
                            r.title.clone()
                        } else {
                            r.description.clone()
                        };
                    }
                    if !plain_caption.is_empty() && plain_caption != label {
                        if label.is_empty() {
                            label = plain_caption.to_string();
                        } else {
                            label = format!("{label} — {plain_caption}");
                        }
                    }
                    if label.is_empty() {
                        head
                    } else {
                        format!("{head} {label}")
                    }
                }
                "chat.voice" => {
                    let mut dur = String::new();
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        dur = crate::protocol::format_duration_ms(r.duration_ms);
                    }
                    if dur.is_empty() {
                        "[Tin nhắn thoại]".to_string()
                    } else {
                        format!("[Tin nhắn thoại • {dur}]")
                    }
                }
                "chat.gif" => {
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        if thumb_url.is_empty()
                            && crate::storage::is_valid_thumb_url_for_msg(&msg_type, &file_url, &file_url)
                        {
                            thumb_url = file_url.clone();
                        }
                        if file_url.is_empty() {
                            file_url = thumb_url.clone();
                        }
                    }
                    if !plain_caption.is_empty() {
                        format!("[GIF] {plain_caption}")
                    } else {
                        "[GIF]".to_string()
                    }
                }
                "chat.recommended" => {
                    if let Some(r) = &resolved {
                        let act_low = r.action.to_ascii_lowercase();
                        if act_low.contains("call") {
                            if act_low.contains("miss") {
                                "[Cuộc gọi nhỡ]".to_string()
                            } else {
                                "[Cuộc gọi]".to_string()
                            }
                        } else if act_low.contains("user") || act_low.contains("phone") {
                            if !r.title.is_empty() {
                                format!("[Danh thiếp] {}", r.title)
                            } else {
                                "[Danh thiếp]".to_string()
                            }
                        } else {
                            file_url = if !r.href.is_empty() {
                                r.href.clone()
                            } else {
                                extract_first_http_url(plain_caption)
                            };
                            if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                                thumb_url = r.thumb.clone();
                            }
                            let caption = if !plain_caption.is_empty() {
                                plain_caption
                            } else {
                                r.title.as_str()
                            };
                            crate::protocol::format_link_card_storage(
                                caption,
                                &r.media_title,
                                &r.description,
                                &file_url,
                            )
                        }
                    } else if !plain_caption.is_empty() {
                        file_url = extract_first_http_url(plain_caption);
                        crate::protocol::format_link_card_storage(plain_caption, "", "", &file_url)
                    } else {
                        "Liên kết chia sẻ".to_string()
                    }
                }
                "chat.webcontent" => {
                    if let Some(r) = &resolved {
                        file_url = if !r.href.is_empty() {
                            r.href.clone()
                        } else {
                            extract_first_http_url(plain_caption)
                        };
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                    } else if !plain_caption.is_empty() {
                        file_url = extract_first_http_url(plain_caption);
                    }
                    if !plain_caption.is_empty() {
                        plain_caption.to_string()
                    } else if let Some(r) = &resolved {
                        crate::protocol::format_link_card_storage(
                            &r.title,
                            &r.media_title,
                            &r.description,
                            &file_url,
                        )
                    } else {
                        "[chat.webcontent]".to_string()
                    }
                }
                "chat.undo" => "[Tin nhắn đã thu hồi]".to_string(),
                "chat.delete" | "chat.delete.everyone" => {
                    msg_type = "chat.delete".to_string();
                    "[Tin nhắn đã xóa]".to_string()
                }
                "chat.location.new" => {
                    if let Some(r) = &resolved {
                        let href_has_coords = !r.href.is_empty()
                            && crate::map_view::extract_map_coords("chat.location.new", "", &r.href)
                                .is_some();
                        file_url = if href_has_coords {
                            r.href.clone()
                        } else if let Some((la, lo)) = r.lat_lon {
                            crate::map_view::google_maps_url(la, lo)
                        } else if !r.href.is_empty() {
                            r.href.clone()
                        } else {
                            extract_first_http_url(plain_caption)
                        };
                        let loc_title = if !r.title.is_empty() {
                            r.title.as_str()
                        } else {
                            plain_caption
                        };
                        if !loc_title.is_empty() {
                            format!("[Vị trí] {loc_title}")
                        } else {
                            "[Vị trí]".to_string()
                        }
                    } else if !plain_caption.is_empty() {
                        file_url = extract_first_http_url(plain_caption);
                        if file_url.is_empty() {
                            if let Some(coords) =
                                crate::map_view::extract_map_coords("chat.location.new", plain_caption, "")
                            {
                                file_url = crate::map_view::google_maps_url(coords.lat, coords.lon);
                            }
                        }
                        format!("[Vị trí] {plain_caption}")
                    } else {
                        "[Vị trí]".to_string()
                    }
                }
                "chat.ecard" | "group.poll" | "chat.todo" => {
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                        let label = if !plain_caption.is_empty() {
                            plain_caption
                        } else if !r.title.is_empty() {
                            r.title.as_str()
                        } else {
                            r.description.as_str()
                        };
                        let prefix = match msg_type.as_str() {
                            "chat.ecard" => "[Thiệp chúc]",
                            "group.poll" => "[Bình chọn]",
                            _ => "[Nhắc việc]",
                        };
                        if label.is_empty() {
                            prefix.to_string()
                        } else {
                            format!("{prefix} {label}")
                        }
                    } else if !plain_caption.is_empty() {
                        plain_caption.to_string()
                    } else {
                        format!("[{msg_type}]")
                    }
                }
                _ => {
                    if let Some(r) = &resolved {
                        file_url = r.href.clone();
                        if crate::storage::is_valid_thumb_url_for_msg(&msg_type, &r.thumb, &file_url) {
                            thumb_url = r.thumb.clone();
                        }
                    }
                    if !plain_caption.is_empty() {
                        plain_caption.to_string()
                    } else if let Some(r) = &resolved {
                        if !r.title.is_empty() {
                            r.title.clone()
                        } else if !r.description.is_empty() {
                            r.description.clone()
                        } else {
                            format!("[{msg_type}]")
                        }
                    } else {
                        format!("[{msg_type}]")
                    }
                }
            };

            messages.push(ChatMessage {
                msg_id,
                cli_msg_id: row_cli_id,
                conv_id: conv_id.clone(),
                sender_id: sender_id.clone(),
                sender_name: sender_name.clone(),
                content,
                thumb_url,
                file_url,
                quote_preview: quote_preview.clone(),
                reactions: String::new(),
                timestamp_ms: raw.ts_ms,
                is_self,
                msg_type,
            });
        }
    }

    let mut unknown_sender_uids: Vec<String> = unknown_senders.into_iter().collect();
    unknown_sender_uids.sort();

    ConvertedCrossResult {
        messages,
        sticker_refs,
        unknown_sender_uids,
        unmapped_conv_fallback_msgs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::BlockEncryptMut;
    type Aes256CbcEnc = cbc::Encryptor<Aes256>;

    fn put_tlv(buf: &mut Vec<u8>, tag: u32, val: &[u8]) {
        buf.extend_from_slice(&tag.to_be_bytes());
        buf.extend_from_slice(&(val.len() as u32).to_be_bytes());
        buf.extend_from_slice(val);
    }

    #[test]
    fn cng_rsa2048_spki_export_and_pkcs1_roundtrip() {
        let kp = RsaSyncKeyPair::generate().expect("RSA-2048 keygen");
        let spki = B64.decode(&kp.public_key_spki_b64).expect("SPKI b64");
        assert_eq!(spki[0], 0x30, "DER SEQUENCE tag");
        // Verify rsaEncryption OID 1.2.840.113549.1.1.1 is present in header
        let oid = [0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
        assert!(spki.windows(oid.len()).any(|w| w == oid));

        let secret = b"ZaloCrossSyncTestKey16B!";
        let mut cb_ct = 0u32;
        let st = unsafe {
            BCryptEncrypt(
                kp.key_handle,
                secret.as_ptr(),
                secret.len() as u32,
                ptr::null(),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                &mut cb_ct,
                BCRYPT_PAD_PKCS1,
            )
        };
        assert!(st >= 0 && cb_ct == 256);

        let mut ct = vec![0u8; cb_ct as usize];
        let mut cb_written = 0u32;
        let st = unsafe {
            BCryptEncrypt(
                kp.key_handle,
                secret.as_ptr(),
                secret.len() as u32,
                ptr::null(),
                ptr::null_mut(),
                0,
                ct.as_mut_ptr(),
                cb_ct,
                &mut cb_written,
                BCRYPT_PAD_PKCS1,
            )
        };
        assert!(st >= 0 && cb_written == 256);
        let b64_ct = B64.encode(&ct);

        let dec = kp.decrypt_pkcs1(&b64_ct).expect("PKCS1 decrypt");
        assert_eq!(dec, secret);
    }

    #[test]
    fn xxhash32_known_vectors() {
        assert_eq!(xxhash32(b"", 0), 0x02CC_5D05);
        assert_eq!(xxhash32(b"hello world", 0), 0xCEBB_6622);
        let long: Vec<u8> = (0..100).map(|i| (i * 17) as u8).collect();
        assert_eq!(xxhash32(&long, 0), xxhash32(&long[..], 0));
        assert_ne!(xxhash32(&long, 0), 0);
    }

    #[test]
    fn v2_decrypt_and_extract_multi_chunk_64kb_boundary() {
        let f1_name = "100001.db";
        let f1_data: Vec<u8> = (0..50_000usize)
            .map(|i| ((i * 7 + (i >> 8)) & 0xff) as u8)
            .collect();
        let f2_name = "group_200002.db";
        let f2_data: Vec<u8> = (0..45_000usize)
            .map(|i| ((i * 13) ^ (i >> 5)) as u8)
            .collect();

        let mut raw_concat = Vec::with_capacity(f1_data.len() + f2_data.len());
        raw_concat.extend_from_slice(&f1_data);
        raw_concat.extend_from_slice(&f2_data);

        let mut compressed = Vec::new();
        lzma_rs::xz_compress(&mut Cursor::new(&raw_concat), &mut compressed)
            .expect("xz_compress");

        // Ensure compressed stream + header exceeds 65,536 bytes so we test chunk boundary reset!
        let mut body_after_hash = Vec::new();
        body_after_hash.extend_from_slice(&2u32.to_be_bytes());
        for (nm, dt) in [(f1_name, &f1_data), (f2_name, &f2_data)] {
            body_after_hash.extend_from_slice(&(nm.len() as u32).to_be_bytes());
            body_after_hash.extend_from_slice(nm.as_bytes());
            body_after_hash.extend_from_slice(&(dt.len() as u32).to_be_bytes());
        }
        body_after_hash.extend_from_slice(&compressed);
        assert!(
            body_after_hash.len() > 65_536,
            "test data should cross 64KB chunk boundary (got {})",
            body_after_hash.len()
        );

        let total_len = 14 + body_after_hash.len();
        let hash = xxhash32(&body_after_hash, 0);

        let mut container = Vec::with_capacity(total_len + 16);
        container.extend_from_slice(b"ZDB4.0");
        container.extend_from_slice(&(total_len as u32).to_be_bytes());
        container.extend_from_slice(&hash.to_be_bytes());
        container.extend_from_slice(&body_after_hash);
        while container.len() % 16 != 0 {
            container.push(0);
        }

        let raw_key = [0x12u8, 0xAB, 0xCD, 0xEF, 0x01, 0x23, 0x45, 0x67, 0x89, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let hex_upper = hex::encode_upper(raw_key);
        let key32 = hex_upper.as_bytes();
        assert_eq!(key32.len(), 32);

        let mut encrypted = Vec::with_capacity(container.len());
        for chunk in container.chunks(65_536) {
            let mut buf = chunk.to_vec();
            let iv = [0u8; 16];
            let mut enc = Aes256CbcEnc::new(
                GenericArray::from_slice(key32),
                GenericArray::from_slice(&iv),
            );
            for block in buf.as_chunks_mut::<16>().0 {
                enc.encrypt_block_mut(GenericArray::from_mut_slice(block));
            }
            encrypted.extend_from_slice(&buf);
        }

        let extracted = decrypt_and_extract_v2(&encrypted, &raw_key).expect("V2 extract");
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].0, f1_name);
        assert_eq!(extracted[0].1, f1_data);
        assert_eq!(extracted[1].0, f2_name);
        assert_eq!(extracted[1].1, f2_data);
    }

    #[test]
    fn parse_bin_net_extracts_attach_quote_mentions() {
        let mut att = Vec::new();
        put_tlv(&mut att, 40, b"sticker");
        put_tlv(&mut att, 41, &14i32.to_be_bytes());
        put_tlv(&mut att, 42, &394i32.to_be_bytes());
        put_tlv(&mut att, 48, b"https://cdn.example/s.png");
        put_tlv(&mut att, 49, b"https://cdn.example/t.png");

        let mut quote = Vec::new();
        put_tlv(&mut quote, 80, &777i32.to_be_bytes());
        put_tlv(&mut quote, 81, &810000123456i64.to_be_bytes());
        put_tlv(&mut quote, 82, &920000654321i64.to_be_bytes());
        put_tlv(&mut quote, 86, "Tin nhắn gốc".as_bytes());
        put_tlv(&mut quote, 88, b"Alice");

        let mut mention = Vec::new();
        put_tlv(&mut mention, 100, &0i32.to_be_bytes());
        put_tlv(&mut mention, 101, &555i32.to_be_bytes());
        put_tlv(&mut mention, 102, &0i32.to_be_bytes());
        put_tlv(&mut mention, 103, &6i32.to_be_bytes());

        let mut root = Vec::new();
        put_tlv(&mut root, 6, &att);
        put_tlv(&mut root, 7, &quote);
        put_tlv(&mut root, 8, &mention);

        let parsed = parse_bin_net(&root);
        assert_eq!(parsed.attachs.len(), 1);
        assert_eq!(parsed.attachs[0].attach_type, "sticker");
        assert_eq!(parsed.attachs[0].cat_id, 14);
        assert_eq!(parsed.attachs[0].id, 394);
        assert_eq!(parsed.attachs[0].href, "https://cdn.example/s.png");
        let pq = parsed.quote.expect("quote present");
        assert_eq!(pq.owner_id, 777);
        assert_eq!(pq.cli_msg_id, 810000123456);
        assert_eq!(pq.global_msg_id, 920000654321);
        assert_eq!(pq.msg, "Tin nhắn gốc");
        assert_eq!(pq.from_d, "Alice");
        assert_eq!(parsed.mentions.len(), 1);
        assert_eq!(parsed.mentions[0].uid, 555);
    }

    #[test]
    fn v1_sqlite_and_message_conversion_produce_clean_chat_messages() {
        let tmp = std::env::temp_dir().join(format!(
            "lvz_mobile_sync_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let db_file = tmp.join("src_1001.db");
        {
            let conn = Connection::open(&db_file).unwrap();
            conn.execute_batch(
                "CREATE TABLE ChatContent (
                    SenderId INTEGER,
                    MsgType INTEGER,
                    GlbMsgId INTEGER,
                    CliMsgId INTEGER,
                    MsgContent TEXT,
                    TimeStamp INTEGER,
                    TTL INTEGER,
                    MsgStatus INTEGER,
                    BinNet BLOB
                );",
            )
            .unwrap();
            let mut att = Vec::new();
            put_tlv(&mut att, 48, b"https://cdn.example/photo.jpg");
            put_tlv(&mut att, 49, b"https://cdn.example/thumb.jpg");
            put_tlv(&mut att, 47, b"Pic");
            let mut root = Vec::new();
            put_tlv(&mut root, 6, &att);

            conn.execute(
                "INSERT INTO ChatContent VALUES (1001, 0, 50001, 50001, 'Xin chao PC', 1700000001000, 0, 1, NULL)",
                [],
            ).unwrap();
            conn.execute(
                "INSERT INTO ChatContent VALUES (9999, 3, 50002, 50002, '', 1700000002000, 0, 1, ?1)",
                rusqlite::params![root],
            ).unwrap();
        }
        let db_bytes = std::fs::read(&db_file).unwrap();
        let raw_rows = extract_raw_rows_v1(&[("1001.db".to_string(), db_bytes)]).unwrap();
        assert_eq!(raw_rows.len(), 2);

        let mut noise_map = ZNoiseMap::default();
        noise_map.uid_map.insert("1001".to_string(), "1000000000000001001".to_string());
        noise_map.uid_map.insert("9999".to_string(), "1000000000000009999".to_string());
        let res = convert_cross_msgs_to_chat_messages(
            &raw_rows,
            "9999",
            "1000000000000009999",
            "Me",
            &noise_map,
        );
        assert_eq!(res.messages.len(), 2);
        let m_photo = res.messages.iter().find(|m| m.msg_id == "50002").unwrap();
        assert!(m_photo.is_self);
        assert_eq!(m_photo.content, "[Hình ảnh] Pic");
        assert_eq!(m_photo.thumb_url, "https://cdn.example/thumb.jpg");
        assert_eq!(m_photo.file_url, "https://cdn.example/photo.jpg");

        let m_text = res.messages.iter().find(|m| m.msg_id == "50001").unwrap();
        assert!(!m_text.is_self);
        assert_eq!(m_text.conv_id, "1000000000000001001");
        assert_eq!(m_text.content, "Xin chao PC");
    }

    #[test]
    fn v0_decrypt_extract_and_sqlite_roundtrip() {
        use cbc::cipher::block_padding::Pkcs7;
        type Aes128CbcEnc = cbc::Encryptor<Aes128>;

        let tmp = std::env::temp_dir().join(format!(
            "lvz_mobile_sync_v0_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let db_file = tmp.join("v0_src.db");
        {
            let conn = Connection::open(&db_file).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (ownerId TEXT, ownerType INTEGER, ts INTEGER);
                 CREATE TABLE chats (ownerId TEXT, fromId TEXT, fromName TEXT, type TEXT, globalMsgId TEXT, cliMsgId TEXT, msg TEXT, attach TEXT, ts INTEGER);",
            )
            .unwrap();
            conn.execute("INSERT INTO threads VALUES ('555', 1, 1700000000000)", []).unwrap();
            conn.execute(
                "INSERT INTO chats VALUES ('555', '222', 'Minh', 'webchat', '8001', '8001', 'Hello V0 group', '{}', 1700000000000)",
                [],
            )
            .unwrap();
        }
        let plain_db = std::fs::read(&db_file).unwrap();
        let mut lzma_buf = Vec::new();
        lzma_rs::lzma_compress(&mut Cursor::new(&plain_db), &mut lzma_buf).expect("lzma_compress");

        let raw_key = b"raw-v0-secret-key";
        let pass_b64 = B64.encode(raw_key);
        let md5_hex = format!("{:x}", Md5::digest(pass_b64.as_bytes()));
        let key16 = &md5_hex.as_bytes()[..16];
        let iv = [0x42u8; 16];

        let mut ct_buf = lzma_buf.clone();
        let pt_len = ct_buf.len();
        ct_buf.resize(pt_len + 16, 0);
        let ct = Aes128CbcEnc::new(GenericArray::from_slice(key16), GenericArray::from_slice(&iv))
            .encrypt_padded_mut::<Pkcs7>(&mut ct_buf, pt_len)
            .unwrap();

        let mut encrypted_pkcs7 = Vec::new();
        encrypted_pkcs7.extend_from_slice(&0u32.to_le_bytes()); // 4B header
        encrypted_pkcs7.extend_from_slice(&[0u8; 64]); // 64B md5 header block
        encrypted_pkcs7.extend_from_slice(&iv); // 16B IV at 68..84
        encrypted_pkcs7.extend_from_slice(ct); // ciphertext at 84..

        let recovered_db = decrypt_and_extract_v0(&encrypted_pkcs7, raw_key).expect("v0 pkcs7 decrypt");
        assert_eq!(recovered_db, plain_db);

        // Also test db-cross-v4-native.node exact 1-byte trailing remainder format (ct.len() % 16 == 1)
        let mut raw_blocks = lzma_buf.clone();
        while raw_blocks.len() % 16 != 0 {
            raw_blocks.push(0);
        }
        let mut enc_raw = Aes128CbcEnc::new(GenericArray::from_slice(key16), GenericArray::from_slice(&iv));
        for block in raw_blocks.as_chunks_mut::<16>().0 {
            use cbc::cipher::BlockEncryptMut;
            enc_raw.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        let mut encrypted_trailer = Vec::new();
        encrypted_trailer.extend_from_slice(&0u32.to_le_bytes());
        encrypted_trailer.extend_from_slice(&[0u8; 64]);
        encrypted_trailer.extend_from_slice(&iv);
        encrypted_trailer.extend_from_slice(&raw_blocks);
        encrypted_trailer.push((lzma_buf.len() % 16) as u8);
        let recovered_trailer =
            decrypt_and_extract_v0(&encrypted_trailer, raw_key).expect("v0 trailer decrypt");
        assert_eq!(recovered_trailer, plain_db);

        let rows = extract_raw_rows_v0(&recovered_db).expect("extract v0");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_group);
        assert_eq!(rows[0].owner_plain_id, "555");
        assert_eq!(rows[0].sender_name, "Minh");
        assert_eq!(rows[0].text, "Hello V0 group");
    }

    #[test]
    fn uid_and_gid_same_numeric_id_never_collide() {
        let raws = vec![
            RawCrossMsg {
                owner_plain_id: "777".to_string(),
                is_group: false,
                sender_plain_id: "777".to_string(),
                sender_name: "Alice".to_string(),
                msg_type_str: "webchat".to_string(),
                global_msg_id: "1".to_string(),
                cli_msg_id: "1".to_string(),
                text: "DM hello".to_string(),
                ts_ms: 1000,
                bin_net: None,
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "777".to_string(),
                is_group: true,
                sender_plain_id: "777".to_string(),
                sender_name: "Alice".to_string(),
                msg_type_str: "webchat".to_string(),
                global_msg_id: "2".to_string(),
                cli_msg_id: "2".to_string(),
                text: "Group hello".to_string(),
                ts_ms: 2000,
                bin_net: None,
                attach_json: None,
            },
        ];
        let mut map = ZNoiseMap::default();
        map.uid_map.insert("777".to_string(), "1000000000000000777".to_string());
        map.gid_map.insert("777".to_string(), "g2000000000000000777".to_string());

        let converted = convert_cross_msgs_to_chat_messages(
            &raws,
            "999",
            "1000000000000000999",
            "Me",
            &map,
        );
        assert_eq!(converted.messages.len(), 2);
        assert_eq!(converted.messages[0].conv_id, "1000000000000000777");
        assert_eq!(converted.messages[0].sender_id, "1000000000000000777");
        assert_eq!(converted.messages[1].conv_id, "g2000000000000000777");
        assert_eq!(converted.messages[1].sender_id, "1000000000000000777");
    }

    #[test]
    fn v2_rejects_excessive_uncompressed_size_bomb() {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&4u32.to_be_bytes());
        body.extend_from_slice(b"1.db");
        body.extend_from_slice(&((MAX_DECOMPRESSED_BYTES as u32) + 1).to_be_bytes());

        let total_len = 14 + body.len();
        let hash = xxhash32(&body, 0);
        let mut container = Vec::new();
        container.extend_from_slice(b"ZDB4.0");
        container.extend_from_slice(&(total_len as u32).to_be_bytes());
        container.extend_from_slice(&hash.to_be_bytes());
        container.extend_from_slice(&body);
        while container.len() % 16 != 0 {
            container.push(0);
        }

        let raw_key = [0x33u8; 16];
        let hex_upper = hex::encode_upper(raw_key);
        let key32 = hex_upper.as_bytes();
        let iv = [0u8; 16];
        let mut enc = Aes256CbcEnc::new(GenericArray::from_slice(key32), GenericArray::from_slice(&iv));
        for block in container.as_chunks_mut::<16>().0 {
            use cbc::cipher::BlockEncryptMut;
            enc.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }

        let err = decrypt_and_extract_v2(&container, &raw_key).unwrap_err();
        assert!(err.contains("exceeds") || err.contains("invalid V2 file size"), "got: {err}");
    }

    #[test]
    fn v1_wal_mode_sqlite_deserializes_and_extracts_rows() {
        let base_dir =
            std::env::temp_dir().join(format!("lvz_wal_test_{}", std::process::id()));
        let ckpt_dir = base_dir.join("ckpt");
        let unckpt_dir = base_dir.join("unckpt");
        let v0_dir = base_dir.join("v0");
        let _ = std::fs::create_dir_all(&ckpt_dir);
        let _ = std::fs::create_dir_all(&unckpt_dir);
        let _ = std::fs::create_dir_all(&v0_dir);

        // 1. Checkpointed WAL-mode Format-1 SQLite DB (header[18]==2, header[19]==2) + trailing NUL filename
        let ckpt_path = ckpt_dir.join("group_7777.db");
        {
            let conn = Connection::open(&ckpt_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE ChatContent (SenderId INT, MsgType INT, GlbMsgId INT, CliMsgId INT, MsgContent TEXT, TimeStamp INT, BinNet BLOB, MsgStatus INT);
                 INSERT INTO ChatContent VALUES (1001, 0, 91001, 81001, 'WAL checkpointed group msg', 1700000100000, X'', 1);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let ckpt_bytes = std::fs::read(&ckpt_path).unwrap();
        assert_eq!(ckpt_bytes[18], 2, "expected WAL format write byte");
        assert_eq!(ckpt_bytes[19], 2, "expected WAL format read byte");

        let (rows, stats) = extract_raw_rows_v1_with_stats(&[(
            "sub/group_7777.db\0".to_string(),
            ckpt_bytes,
        )])
        .expect("extract checkpointed WAL v1");
        assert_eq!(stats.wal_header_patched, 1);
        assert_eq!(stats.open_errors, 0);
        assert_eq!(stats.prepare_errors, 0, "first_error: {:?}", stats.first_error);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].is_group);
        assert_eq!(rows[0].owner_plain_id, "7777");
        assert_eq!(rows[0].text, "WAL checkpointed group msg");

        // 2. Uncheckpointed WAL-mode DB + companion `-wal` file where the row only exists in `-wal`
        let unckpt_path = unckpt_dir.join("8888.db");
        let unckpt_wal_path = unckpt_dir.join("8888.db-wal");
        {
            let conn = Connection::open(&unckpt_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE ChatContent (SenderId INT, MsgType INT, GlbMsgId INT, CliMsgId INT, MsgContent TEXT, TimeStamp INT, BinNet BLOB, MsgStatus INT);
                 PRAGMA wal_checkpoint(TRUNCATE);
                 INSERT INTO ChatContent VALUES (8888, 0, 92001, 82001, 'Row only in -wal frame', 1700000200000, X'', 1);",
            )
            .unwrap();
            let db_bytes = std::fs::read(&unckpt_path).unwrap();
            let wal_bytes = std::fs::read(&unckpt_wal_path).unwrap();
            assert!(!wal_bytes.is_empty(), "expected non-empty companion -wal");

            let (wrows, wstats) = extract_raw_rows_v1_with_stats(&[
                ("8888.db".to_string(), db_bytes),
                ("8888.db-wal".to_string(), wal_bytes),
            ])
            .expect("extract companion wal v1");
            assert_eq!(wstats.wal_companions, 1);
            assert_eq!(wstats.open_errors, 0);
            assert_eq!(wstats.prepare_errors, 0, "first_error: {:?}", wstats.first_error);
            assert_eq!(wrows.len(), 1);
            assert_eq!(wrows[0].text, "Row only in -wal frame");
        }

        // 3. WAL-mode Format-0 SQLite DB also succeeds via InMemorySqlite
        let v0_path = v0_dir.join("v0_wal.db");
        {
            let conn = Connection::open(&v0_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE threads (ownerId TEXT, ownerType INTEGER, ts INTEGER);
                 CREATE TABLE chats (ownerId TEXT, fromId TEXT, fromName TEXT, type TEXT, globalMsgId TEXT, cliMsgId TEXT, msg TEXT, attach TEXT, ts INTEGER);
                 INSERT INTO threads VALUES ('555', 0, 1700000000000);
                 INSERT INTO chats VALUES ('555', '555', 'Peer', 'webchat', '93001', '93001', 'V0 WAL msg', '{}', 1700000300000);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        }
        let v0_bytes = std::fs::read(&v0_path).unwrap();
        assert_eq!(v0_bytes[18], 2);
        let v0_rows = extract_raw_rows_v0(&v0_bytes).expect("extract WAL v0");
        assert_eq!(v0_rows.len(), 1);
        assert_eq!(v0_rows[0].text, "V0 WAL msg");
    }

    #[test]
    fn v1_extract_removes_500_limit_and_handles_prefixes_and_msg_status_zero() {
        let base_dir =
            std::env::temp_dir().join(format!("lvz_v1_full_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base_dir);
        let db1 = base_dir.join("u1001.db");
        let db2 = base_dir.join("g2002.DB");
        {
            let mut conn = Connection::open(&db1).unwrap();
            conn.execute_batch(
                "CREATE TABLE ChatContent (SenderId INT, MsgType INT, GlbMsgId INT, CliMsgId INT, MsgContent TEXT, TimeStamp INT, BinNet BLOB, MsgStatus INT);",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            for i in 1..=650i64 {
                let status = if i % 10 == 0 { 0 } else { 1 };
                let cli: Option<i64> = if i % 15 == 0 { None } else { Some(800_000 + i) };
                let mtype = match i {
                    645 => 25,
                    646 => 26,
                    647 => 99,
                    _ => 0,
                };
                tx.execute(
                    "INSERT INTO ChatContent VALUES (1001, ?1, ?2, ?3, ?4, ?5, NULL, ?6)",
                    rusqlite::params![mtype, 900_000 + i, cli, format!("Msg {i}"), 1_700_000_000_000 + i, status],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        {
            let conn = Connection::open(&db2).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (fromId INT, type INT, globalMsgId INT, clientMsgId INT, msg TEXT, ts INT);
                 INSERT INTO messages VALUES (333, 0, 7001, 7001, 'Fallback table msg', 1700000001000);",
            )
            .unwrap();
        }
        let files = vec![
            ("u1001.db".to_string(), std::fs::read(&db1).unwrap()),
            ("nested/g2002.DB".to_string(), std::fs::read(&db2).unwrap()),
        ];
        let (rows, stats) = extract_raw_rows_v1_consuming(files).unwrap();
        assert_eq!(stats.open_errors, 0);
        assert_eq!(stats.prepare_errors, 0, "first_error: {:?}", stats.first_error);
        let u1_rows: Vec<&RawCrossMsg> = rows.iter().filter(|r| r.owner_plain_id == "1001" && !r.is_group).collect();
        let g2_rows: Vec<&RawCrossMsg> = rows.iter().filter(|r| r.owner_plain_id == "2002" && r.is_group).collect();
        assert_eq!(u1_rows.len(), 650, "must not truncate at 500 or drop status=0/NULL cliMsgId");
        assert!(u1_rows.iter().any(|r| r.msg_type_str == "chat.video.live.msg"));
        assert!(u1_rows.iter().any(|r| r.msg_type_str == "group.poll"));
        assert!(u1_rows.iter().any(|r| r.text == "Msg 647"));
        assert_eq!(g2_rows.len(), 1);
        assert_eq!(g2_rows[0].text, "Fallback table msg");
    }

    #[test]
    fn v0_extract_exceeds_20000_cap() {
        let base_dir = std::env::temp_dir().join(format!("lvz_v0_full_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base_dir);
        let db_path = base_dir.join("v0_big.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE threads (ownerId TEXT, ownerType INTEGER, ts INTEGER);
                 CREATE TABLE chats (ownerId TEXT, fromId TEXT, fromName TEXT, type TEXT, globalMsgId TEXT, cliMsgId TEXT, msg TEXT, attach TEXT, ts INTEGER);
                 INSERT INTO threads VALUES ('1001', 0, 1700000000000);",
            )
            .unwrap();
            let tx = conn.transaction().unwrap();
            for i in 1..=20_050i64 {
                tx.execute(
                    "INSERT INTO chats VALUES ('1001', '1001', 'Peer', 'webchat', ?1, ?1, 'hi', '{}', ?2)",
                    rusqlite::params![i.to_string(), 1_700_000_000_000 + i],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let bytes = std::fs::read(&db_path).unwrap();
        let rows = extract_raw_rows_v0(&bytes).unwrap();
        assert_eq!(rows.len(), 20_050);
    }

    #[test]
    fn convert_cross_msgs_handles_multi_attach_params_location_collisions_and_unmapped_fallback() {
        let mut att1 = Vec::new();
        put_tlv(&mut att1, 48, b"https://cdn.example/p1.jpg");
        put_tlv(&mut att1, 49, b"https://cdn.example/t1.jpg");
        let mut att2 = Vec::new();
        put_tlv(&mut att2, 46, br#"{"hdUrl":"https://cdn.example/p2.jpg","thumbUrl":"https://cdn.example/t2.jpg"}"#);
        let mut multi_bin = Vec::new();
        put_tlv(&mut multi_bin, 6, &att1);
        put_tlv(&mut multi_bin, 6, &att2);

        let mut rec_att = Vec::new();
        put_tlv(&mut rec_att, 47, b"Rust Docs");
        put_tlv(&mut rec_att, 50, b"Official book");
        put_tlv(&mut rec_att, 46, br#"{"href":"https://doc.rust-lang.org","mediaTitle":"The Rust Programming Language","thumb":"https://doc.rust-lang.org/thumb.png"}"#);
        let mut rec_bin = Vec::new();
        put_tlv(&mut rec_bin, 6, &rec_att);

        let mut loc_att = Vec::new();
        put_tlv(&mut loc_att, 47, b"Ben Thanh");
        put_tlv(&mut loc_att, 46, br#"{"latitude":10.772,"longitude":106.698}"#);
        let mut loc_bin = Vec::new();
        put_tlv(&mut loc_bin, 6, &loc_att);

        let raws = vec![
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Peer".to_string(),
                msg_type_str: "chat.photo".to_string(),
                global_msg_id: "501".to_string(),
                cli_msg_id: "501".to_string(),
                text: "Album caption".to_string(),
                ts_ms: 1000,
                bin_net: Some(parse_bin_net(&multi_bin)),
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Peer".to_string(),
                msg_type_str: "chat.recommended".to_string(),
                global_msg_id: "0".to_string(),
                cli_msg_id: "777".to_string(),
                text: String::new(),
                ts_ms: 2000,
                bin_net: Some(parse_bin_net(&rec_bin)),
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Peer".to_string(),
                msg_type_str: "chat.location.new".to_string(),
                global_msg_id: "-1".to_string(),
                cli_msg_id: "777".to_string(),
                text: String::new(),
                ts_ms: 3000,
                bin_net: Some(parse_bin_net(&loc_bin)),
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "888888".to_string(),
                is_group: false,
                sender_plain_id: "888888".to_string(),
                sender_name: "OA".to_string(),
                msg_type_str: "webchat".to_string(),
                global_msg_id: "901".to_string(),
                cli_msg_id: "901".to_string(),
                text: "Kept unmapped OA".to_string(),
                ts_ms: 4000,
                bin_net: None,
                attach_json: None,
            },
        ];

        let mut map = ZNoiseMap::default();
        map.uid_map.insert("1001".to_string(), "1000000000000001001".to_string());
        let res = convert_cross_msgs_to_chat_messages(
            &raws,
            "999",
            "1000000000000000999",
            "Me",
            &map,
        );

        assert_eq!(res.messages.len(), 5, "multi-attach + collision disambiguation + unmapped OA");
        assert_eq!(res.unmapped_conv_fallback_msgs, 1);

        let photos: Vec<&ChatMessage> = res.messages.iter().filter(|m| m.msg_type == "chat.photo").collect();
        assert_eq!(photos.len(), 2);
        assert_eq!(photos[0].file_url, "https://cdn.example/p1.jpg");
        assert_eq!(photos[1].file_url, "https://cdn.example/p2.jpg");
        assert!(photos[0].content.contains("Album caption"));
        assert_ne!(photos[0].msg_id, photos[1].msg_id);

        let rec = res.messages.iter().find(|m| m.msg_type == "chat.recommended").unwrap();
        assert_eq!(rec.file_url, "https://doc.rust-lang.org");
        assert_eq!(rec.thumb_url, "https://doc.rust-lang.org/thumb.png");
        assert!(rec.content.contains("Rust Docs"));
        assert!(rec.content.contains("The Rust Programming Language"));

        let loc = res.messages.iter().find(|m| m.msg_type == "chat.location.new").unwrap();
        assert_eq!(loc.file_url, "https://maps.google.com/?q=10.772000,106.698000");
        assert_ne!(loc.msg_id, rec.msg_id, "shared cli_msg_id must not collide");

        let oa = res.messages.iter().find(|m| m.conv_id == "888888").unwrap();
        assert_eq!(oa.content, "Kept unmapped OA");
    }

    #[test]
    fn p0_5_v0_rejects_oversized_lzma_dictionary_before_decompress() {
        type Aes128CbcEnc = cbc::Encryptor<Aes128>;

        // Craft a 13-byte LZMA header declaring a 128 MiB dictionary (> 64 MiB cap)
        let mut fake_lzma = vec![0u8; 32];
        fake_lzma[0] = 0x5d; // standard lc=3, lp=0, pb=2
        fake_lzma[1..5].copy_from_slice(&(128u32 * 1024 * 1024).to_le_bytes());
        fake_lzma[5..13].copy_from_slice(&1024u64.to_le_bytes());

        let raw_key = b"dict-bomb-test-key";
        let pass_b64 = B64.encode(raw_key);
        let md5_hex = format!("{:x}", Md5::digest(pass_b64.as_bytes()));
        let key16 = &md5_hex.as_bytes()[..16];
        let iv = [0x11u8; 16];

        let mut ct = fake_lzma.clone();
        let mut enc = Aes128CbcEnc::new(GenericArray::from_slice(key16), GenericArray::from_slice(&iv));
        for block in ct.as_chunks_mut::<16>().0 {
            enc.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&[0u8; 64]);
        payload.extend_from_slice(&iv);
        payload.extend_from_slice(&ct);

        let err = decrypt_and_extract_v0(&payload, raw_key).unwrap_err();
        assert!(
            err.contains("dictionary size") && err.contains("limit"),
            "expected LZMA dict cap rejection, got: {err}"
        );
    }

    #[test]
    fn p1_18_binnet_64bit_integers_and_v0_trailing_0x01_no_false_pkcs7_strip() {
        // 1. BinNet 8-byte 64-bit owner_id, uid, id (both > i32::MAX and < 2^32) + be_i32 on 8 bytes
        let big_owner: i64 = 5_123_456_789;
        let small_8b_uid: i64 = 777;
        let big_attach_id: i64 = 9_876_543_210;

        let mut att = Vec::new();
        put_tlv(&mut att, 41, &42i64.to_be_bytes()); // 8-byte small i32 -> must read low 4 bytes (42, not 0!)
        put_tlv(&mut att, 42, &big_attach_id.to_be_bytes());

        let mut quote = Vec::new();
        put_tlv(&mut quote, 80, &big_owner.to_be_bytes());
        put_tlv(
            &mut quote,
            86,
            r#"{"title":"Ảnh hóa đơn","href":"https://example.org/bill.jpg"}"#.as_bytes(),
        );
        put_tlv(&mut quote, 88, b"Bob");

        let mut mention = Vec::new();
        put_tlv(&mut mention, 101, &small_8b_uid.to_be_bytes());

        let mut root = Vec::new();
        put_tlv(&mut root, 6, &att);
        put_tlv(&mut root, 7, &quote);
        put_tlv(&mut root, 8, &mention);

        let parsed = parse_bin_net(&root);
        assert_eq!(parsed.attachs[0].cat_id, 42);
        assert_eq!(parsed.attachs[0].id, big_attach_id);
        assert_eq!(parsed.quote.as_ref().unwrap().owner_id, big_owner);
        assert_eq!(parsed.mentions[0].uid, small_8b_uid);

        // Clean quote.msg JSON (P2-9)
        let raw_q = RawCrossMsg {
            owner_plain_id: "1001".to_string(),
            is_group: false,
            sender_plain_id: "1001".to_string(),
            sender_name: "Bob".to_string(),
            msg_type_str: "webchat".to_string(),
            global_msg_id: "9001".to_string(),
            cli_msg_id: "9001".to_string(),
            text: "Xem nhé".to_string(),
            ts_ms: 1000,
            bin_net: Some(parsed),
            attach_json: None,
        };
        let conv_q = convert_cross_msgs_to_chat_messages(&[raw_q], "999", "999", "Me", &ZNoiseMap::default());
        assert_eq!(conv_q.messages[0].quote_preview, "Bob: Ảnh hóa đơn");

        // 2. V0 unpadded LZMA whose exact consumed length % 16 == 0 and final byte == 0x01
        //    (verifying that stripping the trailing 0x01 fails, while raw-LZMA-first succeeds).
        type Aes128CbcEnc = cbc::Encryptor<Aes128>;
        let mut chosen: Option<(Vec<u8>, Vec<u8>)> = None;
        for seed in 0u64..2048 {
            let len = 20usize + (seed as usize % 64);
            let mut state = seed
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(0xBF58_476D_1CE4_E5B9);
            let mut plain = Vec::with_capacity(len);
            for _ in 0..len {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                plain.push((state >> 56) as u8);
            }
            let opts = lzma_rs::compress::Options {
                unpacked_size: lzma_rs::compress::UnpackedSize::WriteToHeader(Some(
                    plain.len() as u64,
                )),
            };
            let mut lzma_buf = Vec::new();
            lzma_rs::lzma_compress_with_options(&mut Cursor::new(&plain), &mut lzma_buf, &opts)
                .unwrap();
            let mut cur = Cursor::new(&lzma_buf);
            let mut decoded = Vec::new();
            if lzma_rs::lzma_decompress(&mut cur, &mut decoded).is_ok() && decoded == plain {
                let consumed = cur.position() as usize;
                if consumed >= 16 && consumed.is_multiple_of(16) {
                    // RangeDecoder's final consumed byte is the LSB of `code` (within a >=2^24 range),
                    // so a real LZMA encoder can emit 0x01 there while stripping it triggers UnexpectedEof.
                    let mut exact = lzma_buf[..consumed].to_vec();
                    exact[consumed - 1] = 0x01;
                    let mut recheck = Vec::new();
                    let raw_ok = lzma_rs::lzma_decompress(&mut Cursor::new(&exact), &mut recheck)
                        .is_ok()
                        && recheck == plain;
                    let stripped_fails = lzma_rs::lzma_decompress(
                        &mut Cursor::new(&exact[..consumed - 1]),
                        &mut Vec::new(),
                    )
                    .is_err();
                    if raw_ok && stripped_fails {
                        chosen = Some((plain, exact));
                        break;
                    }
                }
            }
        }
        let (plain_01, lzma_01) = chosen
            .expect("should produce a 16-byte-aligned LZMA stream ending in required 0x01 byte");
        let raw_key = b"v0-0x01-test-key";
        let pass_b64 = B64.encode(raw_key);
        let md5_hex = format!("{:x}", Md5::digest(pass_b64.as_bytes()));
        let key16 = &md5_hex.as_bytes()[..16];
        let iv = [0x24u8; 16];
        let mut ct = lzma_01;
        let mut enc = Aes128CbcEnc::new(GenericArray::from_slice(key16), GenericArray::from_slice(&iv));
        for block in ct.as_chunks_mut::<16>().0 {
            enc.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }
        let mut encrypted = Vec::new();
        encrypted.extend_from_slice(&0u32.to_le_bytes());
        encrypted.extend_from_slice(&[0u8; 64]);
        encrypted.extend_from_slice(&iv);
        encrypted.extend_from_slice(&ct);

        let recovered = decrypt_and_extract_v0(&encrypted, raw_key)
            .expect("unpadded LZMA ending in 0x01 must not be falsely PKCS#7 stripped");
        assert_eq!(recovered, plain_01);

        // 3. Genuine PKCS#7-padded V0 stream (EOS-marked LZMA) still succeeds via PKCS#7 fallback
        use cbc::cipher::block_padding::Pkcs7;
        let mut eos_lzma = Vec::new();
        lzma_rs::lzma_compress(&mut Cursor::new(&plain_01), &mut eos_lzma).unwrap();
        let pt_len = eos_lzma.len();
        eos_lzma.resize(pt_len + 16, 0);
        let ct_pkcs7 =
            Aes128CbcEnc::new(GenericArray::from_slice(key16), GenericArray::from_slice(&iv))
                .encrypt_padded_mut::<Pkcs7>(&mut eos_lzma, pt_len)
                .unwrap();
        let mut enc_pkcs7 = Vec::new();
        enc_pkcs7.extend_from_slice(&0u32.to_le_bytes());
        enc_pkcs7.extend_from_slice(&[0u8; 64]);
        enc_pkcs7.extend_from_slice(&iv);
        enc_pkcs7.extend_from_slice(ct_pkcs7);
        let recovered_pkcs7 = decrypt_and_extract_v0(&enc_pkcs7, raw_key)
            .expect("PKCS#7-padded V0 stream must still succeed via fallback");
        assert_eq!(recovered_pkcs7, plain_01);
    }

    #[test]
    fn p1_2_p1_12_p1_13_p1_17_p2_9_cross_sync_media_coords_chunks_and_v0_normalization() {
        // 1. Cross-chunk deterministic synthetic IDs never collide across separate chunk calls
        let row_chunk_a = RawCrossMsg {
            owner_plain_id: "1001".to_string(),
            is_group: false,
            sender_plain_id: "1001".to_string(),
            sender_name: "Alice".to_string(),
            msg_type_str: "webchat".to_string(),
            global_msg_id: "0".to_string(),
            cli_msg_id: "0".to_string(),
            text: "Chunk A message".to_string(),
            ts_ms: 1700000000000,
            bin_net: None,
            attach_json: None,
        };
        let row_chunk_b = RawCrossMsg {
            text: "Chunk B message".to_string(),
            ..row_chunk_a.clone()
        };
        let map = ZNoiseMap::default();
        let res_a = convert_cross_msgs_to_chat_messages(&[row_chunk_a], "999", "999", "Me", &map);
        let res_b = convert_cross_msgs_to_chat_messages(&[row_chunk_b], "999", "999", "Me", &map);
        assert_ne!(
            res_a.messages[0].msg_id, res_b.messages[0].msg_id,
            "separate chunks at idx=0 must produce distinct synthetic IDs"
        );

        // 2. P1-2: Non-image thumb URLs (dlfl.vn, .mp4, x.com, normalUrl/oriUrl on share.file) rejected
        let mut bad_file_att = Vec::new();
        put_tlv(&mut bad_file_att, 47, b"archive.zip");
        put_tlv(&mut bad_file_att, 48, b"https://file-stal-14.dlfl.vn/gr/abc");
        put_tlv(
            &mut bad_file_att,
            46,
            br#"{"oriUrl":"https://file-stal-14.dlfl.vn/gr/abc","normalUrl":"https://cdn.example/clip.mp4"}"#,
        );
        let mut bad_file_bin = Vec::new();
        put_tlv(&mut bad_file_bin, 6, &bad_file_att);

        let mut bad_rec_att = Vec::new();
        put_tlv(&mut bad_rec_att, 47, b"Tweet");
        put_tlv(&mut bad_rec_att, 48, b"https://x.com/user/status/999");
        put_tlv(&mut bad_rec_att, 49, b"https://x.com/user/status/999");
        let mut bad_rec_bin = Vec::new();
        put_tlv(&mut bad_rec_bin, 6, &bad_rec_att);

        // 3. P1-13: Stringified & nested geo coords + V0 latitude/params + P2-9 chat.file multi-attach
        let loc_v0_json: Value = serde_json::from_str(
            r#"{"latitude":"10.7769","lng":"106.7009","title":"Nhà Thờ Đức Bà"}"#,
        )
        .unwrap();
        let loc_geo_json: Value = serde_json::from_str(
            r#"{"params":{"geo":{"lat":"21.0285","lon":"105.8542"}},"title":"Hà Nội"}"#,
        )
        .unwrap();
        let multi_chat_file_json: Value = serde_json::from_str(
            r#"{"attach":[{"title":"a.pdf","href":"https://cdn.example/a.pdf"},{"title":"b.pdf","href":"https://cdn.example/b.pdf"}]}"#,
        )
        .unwrap();

        let rows = vec![
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "u1001".to_string(), // P1-17 u-prefix sender normalized
                sender_name: "Alice".to_string(),
                msg_type_str: "share.file".to_string(),
                global_msg_id: "101".to_string(),
                cli_msg_id: "101".to_string(),
                text: String::new(),
                ts_ms: 1000,
                bin_net: Some(parse_bin_net(&bad_file_bin)),
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "u999".to_string(), // matches raw_self_uid="999" after u-strip
                sender_name: String::new(),
                msg_type_str: "chat.recommended".to_string(),
                global_msg_id: "102".to_string(),
                cli_msg_id: "102".to_string(),
                text: String::new(),
                ts_ms: 2000,
                bin_net: Some(parse_bin_net(&bad_rec_bin)),
                attach_json: None,
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Alice".to_string(),
                msg_type_str: "chat.location.new".to_string(),
                global_msg_id: "103".to_string(),
                cli_msg_id: "103".to_string(),
                text: String::new(),
                ts_ms: 3000,
                bin_net: None,
                attach_json: Some(loc_v0_json),
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Alice".to_string(),
                msg_type_str: "chat.location.new".to_string(),
                global_msg_id: "104".to_string(),
                cli_msg_id: "104".to_string(),
                text: String::new(),
                ts_ms: 4000,
                bin_net: None,
                attach_json: Some(loc_geo_json),
            },
            RawCrossMsg {
                owner_plain_id: "1001".to_string(),
                is_group: false,
                sender_plain_id: "1001".to_string(),
                sender_name: "Alice".to_string(),
                msg_type_str: "chat.file".to_string(),
                global_msg_id: "105".to_string(),
                cli_msg_id: "105".to_string(),
                text: String::new(),
                ts_ms: 5000,
                bin_net: None,
                attach_json: Some(multi_chat_file_json),
            },
        ];

        let mut zmap = ZNoiseMap::default();
        zmap.uid_map.insert("1001".to_string(), "1000000000000001001".to_string());
        let res = convert_cross_msgs_to_chat_messages(&rows, "999", "1000000000000000999", "Me", &zmap);

        let f_msg = res.messages.iter().find(|m| m.msg_id == "101").unwrap();
        assert_eq!(f_msg.thumb_url, "", "dlfl.vn / mp4 must not populate share.file thumb_url");
        assert_eq!(f_msg.sender_id, "1000000000000001001", "u1001 must normalize for znoise");

        let rec_msg = res.messages.iter().find(|m| m.msg_id == "102").unwrap();
        assert!(rec_msg.is_self, "u999 must normalize to match raw_self_uid");
        assert_eq!(rec_msg.thumb_url, "", "x.com webpage URL must not populate thumb_url");

        let loc1 = res.messages.iter().find(|m| m.msg_id == "103").unwrap();
        assert_eq!(loc1.file_url, "https://maps.google.com/?q=10.776900,106.700900");
        assert_eq!(loc1.content, "[Vị trí] Nhà Thờ Đức Bà");

        let loc2 = res.messages.iter().find(|m| m.msg_id == "104").unwrap();
        assert_eq!(loc2.file_url, "https://maps.google.com/?q=21.028500,105.854200");
        assert_eq!(loc2.content, "[Vị trí] Hà Nội");

        let chat_files: Vec<&ChatMessage> = res.messages.iter().filter(|m| m.msg_type == "chat.file").collect();
        assert_eq!(chat_files.len(), 2, "chat.file V0 attach array must expand multi-attach");
        assert_eq!(chat_files[0].file_url, "https://cdn.example/a.pdf");
        assert_eq!(chat_files[1].file_url, "https://cdn.example/b.pdf");
    }

    #[test]
    fn p2_9_v2_handles_long_filename_and_xz_4byte_nul_stream_padding() {
        let long_name = format!("{}/100001.db", "nested_folder_segment".repeat(8));
        assert!(long_name.len() > 128, "filename exceeds legacy 128-byte cap");
        let f1_data = b"part-one-sqlite-payload".to_vec();
        let f2_data = b"part-two-sqlite-payload".to_vec();

        let mut xz1 = Vec::new();
        lzma_rs::xz_compress(&mut Cursor::new(&f1_data), &mut xz1).unwrap();
        let mut xz2 = Vec::new();
        lzma_rs::xz_compress(&mut Cursor::new(&f2_data), &mut xz2).unwrap();

        let mut compressed_concat = Vec::new();
        compressed_concat.extend_from_slice(&xz1);
        compressed_concat.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]); // 8-byte XZ NUL stream padding
        compressed_concat.extend_from_slice(&xz2);

        let mut body = Vec::new();
        body.extend_from_slice(&2u32.to_be_bytes());
        for (nm, dt) in [(long_name.as_str(), &f1_data), ("200002.db", &f2_data)] {
            body.extend_from_slice(&(nm.len() as u32).to_be_bytes());
            body.extend_from_slice(nm.as_bytes());
            body.extend_from_slice(&(dt.len() as u32).to_be_bytes());
        }
        body.extend_from_slice(&compressed_concat);

        let total_len = 14 + body.len();
        let hash = xxhash32(&body, 0);
        let mut container = Vec::new();
        container.extend_from_slice(b"ZDB4.0");
        container.extend_from_slice(&(total_len as u32).to_be_bytes());
        container.extend_from_slice(&hash.to_be_bytes());
        container.extend_from_slice(&body);
        while container.len() % 16 != 0 {
            container.push(0);
        }

        let raw_key = [0x55u8; 16];
        let hex_upper = hex::encode_upper(raw_key);
        let key32 = hex_upper.as_bytes();
        let iv = [0u8; 16];
        let mut enc = Aes256CbcEnc::new(GenericArray::from_slice(key32), GenericArray::from_slice(&iv));
        for block in container.as_chunks_mut::<16>().0 {
            enc.encrypt_block_mut(GenericArray::from_mut_slice(block));
        }

        let extracted = decrypt_and_extract_v2(&container, &raw_key).expect("V2 extract with long path + XZ NUL padding");
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].0, long_name);
        assert_eq!(extracted[0].1, f1_data);
        assert_eq!(extracted[1].0, "200002.db");
        assert_eq!(extracted[1].1, f2_data);
    }
}
