//! Pure-Rust document extraction (PDF, DOCX, XLSX, PPTX, TXT/MD/CSV/JSON, Images)
//! and multi-format document export (DOCX OOXML, CSV+BOM, MD, TXT, JSON, HTML, Edge-PDF).
//! Compiled into the optional `LVZ-AI.exe` companion binary so core `LVZ.exe` remains slim.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use flate2::read::{DeflateDecoder, ZlibDecoder};
use flate2::write::DeflateEncoder;
use flate2::Compression;
use std::collections::{BTreeMap, HashMap};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_READ_FILE_BYTES: u64 = 24 * 1024 * 1024;
const MAX_VISION_BYTES: usize = 12 * 1024 * 1024;
const MAX_PDF_ATTACH_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECOMPRESSED_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECOMPRESSED_PDF_STREAM_BYTES: usize = 24 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDocument {
    pub filename: String,
    pub format_label: String,
    pub text: String,
    pub image_data_url: Option<String>,
    pub pdf_data_url: Option<String>,
    pub truncated: bool,
    pub note: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Docx,
    Markdown,
    Text,
    Csv,
    Json,
    Html,
    Pdf,
}

impl ExportFormat {
    pub fn from_str_or_ext(raw: &str) -> Self {
        let lower = raw.trim().trim_start_matches('.').to_ascii_lowercase();
        match lower.as_str() {
            "docx" | "doc" | "word" => Self::Docx,
            "md" | "markdown" => Self::Markdown,
            "csv" | "excel" => Self::Csv,
            "json" => Self::Json,
            "html" | "htm" => Self::Html,
            "pdf" => Self::Pdf,
            _ => Self::Text,
        }
    }

    pub fn ext(self) -> &'static str {
        match self {
            Self::Docx => "docx",
            Self::Markdown => "md",
            Self::Text => "txt",
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Html => "html",
            Self::Pdf => "pdf",
        }
    }
}

pub fn sanitize_export_filename(raw: &str, format: ExportFormat) -> String {
    let base = Path::new(raw.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("lvz_ai_output")
        .trim();
    let stem_raw = match Path::new(base).file_stem().and_then(|s| s.to_str()) {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => "lvz_ai_output",
    };
    let mut clean: String = stem_raw
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .take(96)
        .collect();
    clean = clean.trim_matches(['.', ' ']).to_string();
    if clean.is_empty() {
        clean = "lvz_ai_output".to_string();
    }
    let upper = clean.to_ascii_uppercase();
    let reserved = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if reserved.contains(&upper.as_str()) {
        clean.push_str("_file");
    }
    format!("{clean}.{}", format.ext())
}

pub fn extract_document(path: &Path) -> Result<ExtractedDocument, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("Không thể đọc thông tin tệp {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Đường dẫn không phải tệp hợp lệ: {}", path.display()));
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return Err(format!(
            "Tệp quá lớn ({:.1} MB > giới hạn 24 MB).",
            meta.len() as f64 / (1024.0 * 1024.0)
        ));
    }

    let bytes =
        std::fs::read(path).map_err(|e| format!("Không thể đọc tệp {}: {e}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if let Some(mime) = detect_image_mime(&bytes, &ext) {
        if bytes.len() > MAX_VISION_BYTES {
            return Err("Hình ảnh vượt quá giới hạn 12 MB cho AI Vision.".to_string());
        }
        let data_url = format!("data:{mime};base64,{}", B64.encode(&bytes));
        return Ok(ExtractedDocument {
            filename,
            format_label: format!("Hình ảnh ({mime})"),
            text: String::new(),
            image_data_url: Some(data_url),
            pdf_data_url: None,
            truncated: false,
            note: "Ảnh sẽ được phân tích trực tiếp qua AI Vision.".to_string(),
        });
    }

    if ext == "pdf" || bytes.starts_with(b"%PDF-") {
        let extracted = extract_pdf_text(&bytes);
        let meaningful_chars = extracted
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .count();
        let pdf_data_url = if bytes.len() <= MAX_PDF_ATTACH_BYTES && meaningful_chars < 80 {
            Some(format!("data:application/pdf;base64,{}", B64.encode(&bytes)))
        } else {
            None
        };
        let note = if meaningful_chars >= 80 {
            format!("Đã trích xuất {meaningful_chars} ký tự văn bản từ PDF.")
        } else if pdf_data_url.is_some() {
            "PDF ít lớp chữ (hoặc file scan) — sẽ gửi kèm file PDF gốc cho AI đọc trực tiếp."
                .to_string()
        } else {
            return Err(
                "File PDF là bản scan không có lớp văn bản và lớn hơn giới hạn 16 MB."
                    .to_string(),
            );
        };
        return Ok(ExtractedDocument {
            filename,
            format_label: "Tài liệu PDF".to_string(),
            text: extracted,
            image_data_url: None,
            pdf_data_url,
            truncated: false,
            note,
        });
    }

    if matches!(ext.as_str(), "docx" | "xlsx" | "pptx")
        || bytes.starts_with(b"PK\x03\x04")
    {
        if ext == "docx" || (ext.is_empty() && bytes.starts_with(b"PK\x03\x04")) {
            let text = extract_docx_text(&bytes)?;
            return Ok(ExtractedDocument {
                filename,
                format_label: "Tài liệu Word (.docx)".to_string(),
                text,
                image_data_url: None,
                pdf_data_url: None,
                truncated: false,
                note: "Đã đọc nội dung từ word/document.xml.".to_string(),
            });
        }
        if ext == "xlsx" {
            let text = extract_xlsx_text(&bytes)?;
            return Ok(ExtractedDocument {
                filename,
                format_label: "Bảng tính Excel (.xlsx)".to_string(),
                text,
                image_data_url: None,
                pdf_data_url: None,
                truncated: false,
                note: "Đã đọc dữ liệu các trang tính từ workbook.".to_string(),
            });
        }
        if ext == "pptx" {
            let text = extract_pptx_text(&bytes)?;
            return Ok(ExtractedDocument {
                filename,
                format_label: "Trình chiếu PowerPoint (.pptx)".to_string(),
                text,
                image_data_url: None,
                pdf_data_url: None,
                truncated: false,
                note: "Đã đọc nội dung từng slide.".to_string(),
            });
        }
    }

    let decoded = decode_text_bytes(&bytes)?;
    let (final_text, truncated) = cap_chars_with_flag(&decoded, 240_000);
    let label = if ext.is_empty() {
        "Văn bản".to_string()
    } else {
        format!("Tệp .{ext}")
    };
    Ok(ExtractedDocument {
        filename,
        format_label: label,
        text: final_text,
        image_data_url: None,
        pdf_data_url: None,
        truncated,
        note: if truncated {
            "Tệp văn bản dài — đã giữ 240.000 ký tự đầu tiên.".to_string()
        } else {
            "Đã đọc toàn bộ tệp văn bản.".to_string()
        },
    })
}

fn detect_image_mime(bytes: &[u8], ext: &str) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    match ext {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

pub fn decode_text_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Ok(String::from_utf8_lossy(&bytes[3..]).into_owned());
    }
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return Ok(String::from_utf16_lossy(&units));
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        if s.as_bytes().iter().filter(|&&b| b == 0).count() > bytes.len() / 8 {
            return Err("Tệp có vẻ là định dạng nhị phân không phải văn bản thuần.".to_string());
        }
        return Ok(s.to_string());
    }
    let nul_count = bytes.iter().take(512).filter(|&&b| b == 0).count();
    if nul_count > 16 {
        return Err(
            "Không hỗ trợ đọc trực tiếp định dạng nhị phân này (hãy dùng PDF, DOCX, XLSX, PPTX, TXT, CSV, JSON hoặc ảnh)."
                .to_string(),
        );
    }
    Ok(String::from_utf8_lossy(bytes).into_owned())
}

pub fn cap_chars_with_flag(s: &str, max_chars: usize) -> (String, bool) {
    for (count, (idx, _)) in s.char_indices().enumerate() {
        if count >= max_chars {
            return (s[..idx].to_string(), true);
        }
    }
    (s.to_string(), false)
}

pub fn chunk_text_preserving_paragraphs(text: &str, max_chars: usize) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let limit = max_chars.max(512);
    let mut chunks = Vec::new();
    let mut current = String::new();

    for line in trimmed.split('\n') {
        let line_chars = line.chars().count();
        let cur_chars = current.chars().count();
        if !current.is_empty() && cur_chars + line_chars + 1 > limit {
            chunks.push(current.trim().to_string());
            current.clear();
        }
        if line_chars > limit {
            // Hard-split oversized single line cleanly on char boundaries.
            let mut slice_start = 0usize;
            let mut count = 0usize;
            for (idx, _) in line.char_indices() {
                if count >= limit {
                    chunks.push(line[slice_start..idx].to_string());
                    slice_start = idx;
                    count = 0;
                }
                count += 1;
            }
            if slice_start < line.len() {
                current.push_str(&line[slice_start..]);
                current.push('\n');
            }
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim().to_string());
    }
    chunks
}

// =========================================================================
// Pure-Rust PDF Decompression, /ToUnicode CMap & Text Operator Extractor
// =========================================================================

fn read_zlib_capped(raw: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut dec = ZlibDecoder::new(raw);
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = dec.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > cap {
            out.extend_from_slice(&buf[..cap.saturating_sub(out.len())]);
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() || haystack.len() - from < needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

fn extract_pdf_streams(pdf_bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut streams = Vec::new();
    let mut cursor = 0usize;
    while let Some(pos) = find_bytes(pdf_bytes, b"stream", cursor) {
        // Look back briefly for dictionary filter info
        let dict_start = pos.saturating_sub(384);
        let dict_slice = &pdf_bytes[dict_start..pos];
        let mut data_start = pos + 6;
        if data_start < pdf_bytes.len() && pdf_bytes[data_start] == b'\r' {
            data_start += 1;
        }
        if data_start < pdf_bytes.len() && pdf_bytes[data_start] == b'\n' {
            data_start += 1;
        } else {
            cursor = pos + 6;
            continue;
        }
        let Some(end_pos) = find_bytes(pdf_bytes, b"endstream", data_start) else {
            break;
        };
        let raw = &pdf_bytes[data_start..end_pos];
        let has_flate = find_bytes(dict_slice, b"FlateDecode", 0).is_some();
        if has_flate {
            if let Some(decoded) = read_zlib_capped(raw, MAX_DECOMPRESSED_PDF_STREAM_BYTES) {
                streams.push(decoded);
            }
        } else if !has_other_binary_filter(dict_slice) {
            streams.push(raw.to_vec());
        }
        cursor = end_pos + 9;
    }
    streams
}

fn has_other_binary_filter(dict: &[u8]) -> bool {
    find_bytes(dict, b"DCTDecode", 0).is_some()
        || find_bytes(dict, b"JPXDecode", 0).is_some()
        || find_bytes(dict, b"CCITTFaxDecode", 0).is_some()
        || find_bytes(dict, b"JBIG2Decode", 0).is_some()
}

fn decode_utf16be_hex(hex_str: &str) -> String {
    let clean: String = hex_str.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() < 2 {
        return String::new();
    }
    let mut bytes = Vec::with_capacity(clean.len() / 2);
    for &chunk in clean.as_bytes().as_chunks::<2>().0 {
        if let Ok(s) = std::str::from_utf8(&chunk) {
            if let Ok(v) = u8::from_str_radix(s, 16) {
                bytes.push(v);
            }
        }
    }
    if bytes.len() >= 2 && bytes.len().is_multiple_of(2) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_be_bytes(p))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        bytes.into_iter().map(char::from).collect()
    }
}

fn parse_tounicode_cmap(stream_text: &str, out_map: &mut HashMap<u16, String>) {
    let tokens: Vec<&str> = stream_text.split_whitespace().collect();
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i] == "beginbfchar" {
            i += 1;
            while i < tokens.len() && tokens[i] != "endbfchar" {
                if i + 1 < tokens.len()
                    && tokens[i].starts_with('<')
                    && tokens[i + 1].starts_with('<')
                {
                    let src_hex = tokens[i].trim_matches(['<', '>']);
                    let dst_hex = tokens[i + 1].trim_matches(['<', '>']);
                    if let Ok(code) = u16::from_str_radix(src_hex, 16) {
                        let mapped = decode_utf16be_hex(dst_hex);
                        if !mapped.is_empty() {
                            out_map.insert(code, mapped);
                        }
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else if tokens[i] == "beginbfrange" {
            i += 1;
            while i < tokens.len() && tokens[i] != "endbfrange" {
                if i + 2 < tokens.len()
                    && tokens[i].starts_with('<')
                    && tokens[i + 1].starts_with('<')
                {
                    let start_hex = tokens[i].trim_matches(['<', '>']);
                    let end_hex = tokens[i + 1].trim_matches(['<', '>']);
                    if let (Ok(start_c), Ok(end_c)) = (
                        u16::from_str_radix(start_hex, 16),
                        u16::from_str_radix(end_hex, 16),
                    ) {
                        if tokens[i + 2].starts_with('<') {
                            let base_hex = tokens[i + 2].trim_matches(['<', '>']);
                            if let Ok(base_val) = u32::from_str_radix(base_hex, 16) {
                                let span = end_c.saturating_sub(start_c).min(1024);
                                for offset in 0..=span {
                                    if let Some(ch) = char::from_u32(base_val + offset as u32) {
                                        out_map.insert(start_c + offset, ch.to_string());
                                    }
                                }
                            }
                            i += 3;
                            continue;
                        }
                    }
                    i += 1;
                } else {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
}

fn parse_pdf_literal(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'b' => out.push(0x08),
                b'f' => out.push(0x0C),
                b'(' | b')' | b'\\' => out.push(bytes[i]),
                b'\r' => {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        i += 1;
                    }
                }
                b'\n' => {}
                d @ b'0'..=b'7' => {
                    let mut oct = (d - b'0') as u16;
                    for _ in 0..2 {
                        if i + 1 < bytes.len() && matches!(bytes[i + 1], b'0'..=b'7') {
                            i += 1;
                            oct = oct * 8 + (bytes[i] - b'0') as u16;
                        } else {
                            break;
                        }
                    }
                    out.push((oct & 0xFF) as u8);
                }
                other => out.push(other),
            }
            i += 1;
        } else if b == b'(' {
            depth += 1;
            out.push(b);
            i += 1;
        } else if b == b')' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                break;
            }
            out.push(b')');
        } else {
            out.push(b);
            i += 1;
        }
    }
    (out, i)
}

fn decode_pdf_string_bytes(raw: &[u8], cmap: &HashMap<u16, String>) -> String {
    if raw.starts_with(&[0xFE, 0xFF]) && raw.len() >= 4 {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&p| u16::from_be_bytes(p))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if !cmap.is_empty() {
        // Check 2-byte glyph codes first if even length, then 1-byte fallback.
        let mut s2 = String::new();
        let mut matched2 = 0usize;
        if raw.len().is_multiple_of(2) {
            for &pair in raw.as_chunks::<2>().0 {
                let code = u16::from_be_bytes(pair);
                if let Some(ch) = cmap.get(&code) {
                    s2.push_str(ch);
                    matched2 += 1;
                }
            }
        }
        if matched2 > 0 && matched2 * 2 >= raw.len() / 2 {
            return s2;
        }
        let mut s1 = String::new();
        let mut matched1 = 0usize;
        for &b in raw {
            if let Some(ch) = cmap.get(&(b as u16)) {
                s1.push_str(ch);
                matched1 += 1;
            } else if (0x20..=0x7E).contains(&b) {
                s1.push(b as char);
            }
        }
        if matched1 > 0 {
            return s1;
        }
    }
    raw.iter()
        .filter_map(|&b| match b {
            b'\t' | b'\n' | b'\r' | 0x20..=0x7E | 0xA0..=0xFF => Some(b as char),
            _ => None,
        })
        .collect()
}

fn parse_pdf_hex_token(bytes: &[u8], start: usize) -> (Vec<u8>, usize) {
    let mut hex_digits = Vec::new();
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        i += 1;
        if b == b'>' {
            break;
        }
        if b.is_ascii_hexdigit() {
            hex_digits.push(b);
        }
    }
    if !hex_digits.len().is_multiple_of(2) {
        hex_digits.push(b'0');
    }
    let mut out = Vec::with_capacity(hex_digits.len() / 2);
    for &pair in hex_digits.as_chunks::<2>().0 {
        if let Ok(s) = std::str::from_utf8(&pair) {
            if let Ok(val) = u8::from_str_radix(s, 16) {
                out.push(val);
            }
        }
    }
    (out, i)
}

#[derive(Clone)]
enum PdfItem {
    Bytes(Vec<u8>),
    Array(Vec<Vec<u8>>),
    Word(String),
}

fn extract_text_from_content_stream(stream: &[u8], cmap: &HashMap<u16, String>) -> String {
    if find_bytes(stream, b"BT", 0).is_none() {
        return String::new();
    }
    let mut out = String::new();
    let mut stack: Vec<PdfItem> = Vec::new();
    let mut in_text = false;
    let mut i = 0usize;
    while i < stream.len() {
        let b = stream[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'%' {
            while i < stream.len() && stream[i] != b'\n' && stream[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'(' {
            let (raw, next_i) = parse_pdf_literal(stream, i);
            i = next_i;
            if in_text {
                stack.push(PdfItem::Bytes(raw));
            }
            continue;
        }
        if b == b'<' {
            if i + 1 < stream.len() && stream[i + 1] == b'<' {
                i += 2;
                continue;
            }
            let (raw, next_i) = parse_pdf_hex_token(stream, i);
            i = next_i;
            if in_text {
                stack.push(PdfItem::Bytes(raw));
            }
            continue;
        }
        if b == b'[' {
            let mut arr = Vec::new();
            i += 1;
            while i < stream.len() && stream[i] != b']' {
                if stream[i] == b'(' {
                    let (raw, next_i) = parse_pdf_literal(stream, i);
                    i = next_i;
                    arr.push(raw);
                } else if stream[i] == b'<' && !(i + 1 < stream.len() && stream[i + 1] == b'<') {
                    let (raw, next_i) = parse_pdf_hex_token(stream, i);
                    i = next_i;
                    arr.push(raw);
                } else if stream[i] == b'-' || stream[i].is_ascii_digit() {
                    let num_start = i;
                    i += 1;
                    while i < stream.len()
                        && (stream[i].is_ascii_digit() || stream[i] == b'.')
                    {
                        i += 1;
                    }
                    if let Ok(num_s) = std::str::from_utf8(&stream[num_start..i]) {
                        if let Ok(kern) = num_s.parse::<f32>() {
                            if kern < -180.0 {
                                arr.push(b" ".to_vec());
                            }
                        }
                    }
                } else {
                    i += 1;
                }
            }
            if i < stream.len() && stream[i] == b']' {
                i += 1;
            }
            if in_text {
                stack.push(PdfItem::Array(arr));
            }
            continue;
        }
        // Regular operator or word token
        let start = i;
        while i < stream.len()
            && !stream[i].is_ascii_whitespace()
            && !matches!(stream[i], b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'%')
        {
            i += 1;
        }
        let word = String::from_utf8_lossy(&stream[start..i]).into_owned();
        match word.as_str() {
            "BT" => {
                in_text = true;
                stack.clear();
            }
            "ET" => {
                in_text = false;
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                stack.clear();
            }
            "Tj" | "'" | "\"" if in_text => {
                if (word == "'" || word == "\"") && !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                if let Some(PdfItem::Bytes(raw)) = stack.pop() {
                    out.push_str(&decode_pdf_string_bytes(&raw, cmap));
                }
                stack.clear();
            }
            "TJ" if in_text => {
                if let Some(PdfItem::Array(items)) = stack.pop() {
                    for raw in items {
                        if raw == b" " {
                            if !out.ends_with(' ') && !out.ends_with('\n') {
                                out.push(' ');
                            }
                        } else {
                            out.push_str(&decode_pdf_string_bytes(&raw, cmap));
                        }
                    }
                }
                stack.clear();
            }
            "T*" if in_text => {
                if !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                }
                stack.clear();
            }
            "Td" | "TD" if in_text => {
                let ty = stack
                    .pop()
                    .and_then(|x| match x {
                        PdfItem::Word(w) => w.parse::<f32>().ok(),
                        _ => None,
                    })
                    .unwrap_or(0.0);
                let _tx = stack.pop();
                if ty.abs() > 1.0 && !out.ends_with('\n') && !out.is_empty() {
                    out.push('\n');
                } else if !out.ends_with(' ') && !out.ends_with('\n') && !out.is_empty() {
                    out.push(' ');
                }
                stack.clear();
            }
            "Tm" if in_text => {
                if !out.ends_with(' ') && !out.ends_with('\n') && !out.is_empty() {
                    out.push(' ');
                }
                stack.clear();
            }
            _ if in_text => {
                if stack.len() > 16 {
                    stack.clear();
                }
                stack.push(PdfItem::Word(word));
            }
            _ => {}
        }
    }
    out.trim().to_string()
}

pub fn extract_pdf_text(pdf_bytes: &[u8]) -> String {
    let streams = extract_pdf_streams(pdf_bytes);
    let mut cmap = HashMap::new();
    for s in &streams {
        if find_bytes(s, b"beginbfchar", 0).is_some() || find_bytes(s, b"beginbfrange", 0).is_some()
        {
            let text = String::from_utf8_lossy(s);
            parse_tounicode_cmap(&text, &mut cmap);
        }
    }
    let mut parts = Vec::new();
    for s in &streams {
        let extracted = extract_text_from_content_stream(s, &cmap);
        if !extracted.trim().is_empty() {
            parts.push(extracted);
        }
    }
    parts.join("\n\n")
}

// =========================================================================
// Minimal Pure-Rust ZIP / OOXML Reader & XML Extractor (DOCX / XLSX / PPTX)
// =========================================================================

fn read_u16_le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(off)?, *b.get(off + 1)?]))
}

fn read_u32_le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(off)?,
        *b.get(off + 1)?,
        *b.get(off + 2)?,
        *b.get(off + 3)?,
    ]))
}

fn read_zip_entries(zip_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    // Locate End of Central Directory record (PK\x05\x06) near end of file.
    let search_start = zip_bytes.len().saturating_sub(66_000);
    let mut eocd_pos = None;
    let mut i = zip_bytes.len().saturating_sub(22);
    loop {
        if zip_bytes.get(i..i + 4) == Some(b"PK\x05\x06") {
            eocd_pos = Some(i);
            break;
        }
        if i <= search_start {
            break;
        }
        i -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| "Tệp ZIP/Office không hợp lệ (thiếu EOCD).".to_string())?;
    let total_entries = read_u16_le(zip_bytes, eocd + 10).unwrap_or(0) as usize;
    let cd_offset = read_u32_le(zip_bytes, eocd + 16).unwrap_or(0) as usize;
    let cd_size = read_u32_le(zip_bytes, eocd + 12).unwrap_or(0) as usize;
    if cd_offset >= zip_bytes.len() || cd_offset.saturating_add(cd_size) > zip_bytes.len() {
        return Err("Tệp ZIP/Office có bảng mục lục vượt kích thước tệp.".to_string());
    }

    let mut out = BTreeMap::new();
    let mut pos = cd_offset;
    for _ in 0..total_entries.min(4096) {
        if pos + 46 > zip_bytes.len() || zip_bytes.get(pos..pos + 4) != Some(b"PK\x01\x02") {
            break;
        }
        let method = read_u16_le(zip_bytes, pos + 10).unwrap_or(0);
        let comp_size = read_u32_le(zip_bytes, pos + 20).unwrap_or(0) as usize;
        let name_len = read_u16_le(zip_bytes, pos + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(zip_bytes, pos + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(zip_bytes, pos + 32).unwrap_or(0) as usize;
        let local_off = read_u32_le(zip_bytes, pos + 42).unwrap_or(0) as usize;
        let name_start = pos + 46;
        let name_end = name_start.saturating_add(name_len);
        if name_end > zip_bytes.len() {
            break;
        }
        let entry_name = String::from_utf8_lossy(&zip_bytes[name_start..name_end]).into_owned();
        pos = name_end
            .saturating_add(extra_len)
            .saturating_add(comment_len);

        if entry_name.ends_with('/') {
            continue;
        }
        if !entry_name.ends_with(".xml") {
            continue;
        }
        if local_off + 30 > zip_bytes.len()
            || zip_bytes.get(local_off..local_off + 4) != Some(b"PK\x03\x04")
        {
            continue;
        }
        let l_name_len = read_u16_le(zip_bytes, local_off + 26).unwrap_or(0) as usize;
        let l_extra_len = read_u16_le(zip_bytes, local_off + 28).unwrap_or(0) as usize;
        let data_start = local_off
            .saturating_add(30)
            .saturating_add(l_name_len)
            .saturating_add(l_extra_len);
        let data_end = data_start.saturating_add(comp_size);
        if data_end > zip_bytes.len() {
            continue;
        }
        let raw_data = &zip_bytes[data_start..data_end];
        let decompressed = match method {
            0 => raw_data
                .get(..raw_data.len().min(MAX_DECOMPRESSED_ENTRY_BYTES))
                .unwrap_or(&[])
                .to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(raw_data);
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                while let Ok(n) = dec.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    let take = n.min(MAX_DECOMPRESSED_ENTRY_BYTES.saturating_sub(buf.len()));
                    buf.extend_from_slice(&tmp[..take]);
                    if buf.len() >= MAX_DECOMPRESSED_ENTRY_BYTES {
                        break;
                    }
                }
                buf
            }
            _ => continue,
        };
        out.insert(entry_name, decompressed);
    }
    Ok(out)
}

fn unescape_xml(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(semi) = after[..after.len().min(14)].find(';') {
            let ent = &after[1..semi];
            let ch = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                    u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32)
                }
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            if let Some(c) = ch {
                out.push(c);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = &rest[amp + 1..];
    }
    out.push_str(rest);
    out
}

fn extract_docx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let doc_xml = entries
        .get("word/document.xml")
        .ok_or_else(|| "Tệp .docx thiếu word/document.xml.".to_string())?;
    let xml = String::from_utf8_lossy(doc_xml);
    let mut out = String::new();
    let mut pos = 0usize;
    while let Some(lt) = xml[pos..].find('<') {
        let abs_lt = pos + lt;
        let Some(gt_rel) = xml[abs_lt..].find('>') else {
            break;
        };
        let tag = xml[abs_lt + 1..abs_lt + gt_rel].trim();
        let next_pos = abs_lt + gt_rel + 1;
        if tag.starts_with("w:p") && (tag == "w:p" || tag.starts_with("w:p ")) {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
        } else if tag == "/w:p" {
            if !out.ends_with('\n') {
                out.push('\n');
            }
        } else if tag.starts_with("w:tab") {
            out.push('\t');
        } else if tag.starts_with("w:br") {
            out.push('\n');
        } else if tag == "w:t" || tag.starts_with("w:t ") {
            if let Some(close_rel) = xml[next_pos..].find("</w:t>") {
                out.push_str(&unescape_xml(&xml[next_pos..next_pos + close_rel]));
                pos = next_pos + close_rel + 6;
                continue;
            }
        }
        pos = next_pos;
    }
    Ok(out.trim().to_string())
}

fn extract_xlsx_shared_strings(xml: &str) -> Vec<String> {
    let mut list = Vec::new();
    let mut pos = 0usize;
    while let Some(si_rel) = xml[pos..].find("<si") {
        let si_start = pos + si_rel;
        let Some(si_end_rel) = xml[si_start..].find("</si>") else {
            break;
        };
        let block = &xml[si_start..si_start + si_end_rel];
        let mut cell_text = String::new();
        let mut bpos = 0usize;
        while let Some(t_rel) = block[bpos..].find("<t") {
            let t_start = bpos + t_rel;
            let Some(gt) = block[t_start..].find('>') else {
                break;
            };
            let content_start = t_start + gt + 1;
            if let Some(close) = block[content_start..].find("</t>") {
                cell_text.push_str(&unescape_xml(&block[content_start..content_start + close]));
                bpos = content_start + close + 4;
            } else {
                break;
            }
        }
        list.push(cell_text);
        pos = si_start + si_end_rel + 5;
    }
    list
}

fn extract_xlsx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let shared_strings = entries
        .get("xl/sharedStrings.xml")
        .map(|b| extract_xlsx_shared_strings(&String::from_utf8_lossy(b)))
        .unwrap_or_default();

    let mut sheets: Vec<(&String, &Vec<u8>)> = entries
        .iter()
        .filter(|(k, _)| k.starts_with("xl/worksheets/sheet") && k.ends_with(".xml"))
        .collect();
    sheets.sort_by_key(|(k, _)| k.len().to_string() + k);

    let mut out = String::new();
    for (sheet_name, raw) in sheets {
        out.push_str(&format!("=== {sheet_name} ===\n"));
        let xml = String::from_utf8_lossy(raw);
        let mut pos = 0usize;
        while let Some(r_rel) = xml[pos..].find("<row") {
            let r_start = pos + r_rel;
            let Some(r_end_rel) = xml[r_start..].find("</row>") else {
                break;
            };
            let row_xml = &xml[r_start..r_start + r_end_rel];
            let mut row_vals = Vec::new();
            let mut cpos = 0usize;
            while let Some(c_rel) = row_xml[cpos..].find("<c ") {
                let c_start = cpos + c_rel;
                let Some(c_gt) = row_xml[c_start..].find('>') else {
                    break;
                };
                let c_tag = &row_xml[c_start..c_start + c_gt];
                if c_tag.ends_with('/') {
                    cpos = c_start + c_gt + 1;
                    continue;
                }
                let Some(c_end_rel) = row_xml[c_start..].find("</c>") else {
                    break;
                };
                let cell_xml = &row_xml[c_start + c_gt + 1..c_start + c_end_rel];
                let is_shared = c_tag.contains("t=\"s\"");
                let is_inline = c_tag.contains("t=\"inlineStr\"");
                if is_inline {
                    if let (Some(ts), Some(te)) = (cell_xml.find("<t"), cell_xml.find("</t>")) {
                        if let Some(gt) = cell_xml[ts..].find('>') {
                            let val = &cell_xml[ts + gt + 1..te];
                            row_vals.push(unescape_xml(val));
                        }
                    }
                } else if let (Some(vs), Some(ve)) = (cell_xml.find("<v>"), cell_xml.find("</v>")) {
                    let raw_v = &cell_xml[vs + 3..ve];
                    if is_shared {
                        if let Ok(idx) = raw_v.trim().parse::<usize>() {
                            row_vals.push(shared_strings.get(idx).cloned().unwrap_or_default());
                        }
                    } else {
                        row_vals.push(unescape_xml(raw_v));
                    }
                }
                cpos = c_start + c_end_rel + 4;
            }
            if !row_vals.is_empty() {
                out.push_str(&row_vals.join("\t"));
                out.push('\n');
            }
            pos = r_start + r_end_rel + 6;
        }
        out.push('\n');
    }
    Ok(out.trim().to_string())
}

fn extract_pptx_text(bytes: &[u8]) -> Result<String, String> {
    let entries = read_zip_entries(bytes)?;
    let mut slides: Vec<(u32, &Vec<u8>)> = entries
        .iter()
        .filter_map(|(k, v)| {
            let num = k
                .strip_prefix("ppt/slides/slide")
                .and_then(|rest| rest.strip_suffix(".xml"))
                .and_then(|s| s.parse::<u32>().ok())?;
            Some((num, v))
        })
        .collect();
    slides.sort_by_key(|(num, _)| *num);

    let mut out = String::new();
    for (num, raw) in slides {
        let xml = String::from_utf8_lossy(raw);
        let mut slide_lines = Vec::new();
        let mut pos = 0usize;
        while let Some(t_rel) = xml[pos..].find("<a:t>") {
            let t_start = pos + t_rel + 5;
            let Some(t_end_rel) = xml[t_start..].find("</a:t>") else {
                break;
            };
            let txt = unescape_xml(&xml[t_start..t_start + t_end_rel]);
            if !txt.trim().is_empty() {
                slide_lines.push(txt);
            }
            pos = t_start + t_end_rel + 6;
        }
        if !slide_lines.is_empty() {
            out.push_str(&format!("=== Slide {num} ===\n{}\n\n", slide_lines.join("\n")));
        }
    }
    Ok(out.trim().to_string())
}

// =========================================================================
// Multi-Format Document Export (DOCX OOXML, CSV+BOM, JSON, MD, TXT, HTML, PDF)
// =========================================================================

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn write_zip_package(entries: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(data)
            .map_err(|e| format!("Lỗi nén ZIP ({name}): {e}"))?;
        let compressed = encoder
            .finish()
            .map_err(|e| format!("Lỗi hoàn tất nén ZIP ({name}): {e}"))?;
        let local_offset = out.len() as u32;

        // Local file header
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&8u16.to_le_bytes()); // Deflate
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory header
        central_dir.extend_from_slice(b"PK\x01\x02");
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // needed
        central_dir.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
        central_dir.extend_from_slice(&8u16.to_le_bytes()); // Deflate
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    out.extend_from_slice(&central_dir);

    // EOCD
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    Ok(out)
}

fn escape_xml_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() && c != '\n' && c != '\t' => {}
            _ => out.push(c),
        }
    }
    out
}

pub fn build_docx_bytes(content: &str) -> Result<Vec<u8>, String> {
    const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;

    const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;

    let mut body_xml = String::new();
    for line in content.replace("\r\n", "\n").lines() {
        let trimmed = line.trim_end();
        if trimmed.trim().is_empty() {
            body_xml.push_str("<w:p><w:r><w:t xml:space=\"preserve\"> </w:t></w:r></w:p>");
            continue;
        }
        let (is_bold, sz_half_pts, text) = if let Some(h) = trimmed.trim().strip_prefix("# ") {
            (true, 32, h.trim())
        } else if let Some(h) = trimmed.trim().strip_prefix("## ") {
            (true, 26, h.trim())
        } else if let Some(h) = trimmed.trim().strip_prefix("### ") {
            (true, 22, h.trim())
        } else if let Some(b) = trimmed
            .trim()
            .strip_prefix("- ")
            .or_else(|| trimmed.trim().strip_prefix("* "))
        {
            (false, 22, b)
        } else {
            (false, 22, trimmed)
        };
        let display = if !is_bold && (trimmed.trim().starts_with("- ") || trimmed.trim().starts_with("* ")) {
            format!("• {text}")
        } else {
            text.replace("**", "")
        };
        let bold_tag = if is_bold { "<w:b/>" } else { "" };
        body_xml.push_str(&format!(
            "<w:p><w:r><w:rPr><w:rFonts w:ascii=\"Segoe UI\" w:hAnsi=\"Segoe UI\" w:cs=\"Segoe UI\"/>{bold_tag}<w:sz w:val=\"{sz_half_pts}\"/><w:szCs w:val=\"{sz_half_pts}\"/></w:rPr><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
            escape_xml_text(&display)
        ));
    }

    let document_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    {body_xml}
    <w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1440" w:right="1440" w:bottom="1440" w:left="1440"/></w:sectPr>
  </w:body>
</w:document>"#
    );

    write_zip_package(&[
        ("[Content_Types].xml", CONTENT_TYPES.as_bytes()),
        ("_rels/.rels", RELS.as_bytes()),
        ("word/document.xml", document_xml.as_bytes()),
    ])
}

pub fn build_styled_html(title: &str, content: &str) -> String {
    let mut html_body = String::new();
    for line in content.replace("\r\n", "\n").lines() {
        let t = line.trim();
        if t.is_empty() {
            html_body.push_str("<div style=\"height:8px\"></div>\n");
        } else if let Some(h) = t.strip_prefix("# ") {
            html_body.push_str(&format!("<h1>{}</h1>\n", escape_xml_text(h.trim())));
        } else if let Some(h) = t.strip_prefix("## ") {
            html_body.push_str(&format!("<h2>{}</h2>\n", escape_xml_text(h.trim())));
        } else if let Some(h) = t.strip_prefix("### ") {
            html_body.push_str(&format!("<h3>{}</h3>\n", escape_xml_text(h.trim())));
        } else if let Some(b) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            html_body.push_str(&format!("<li>{}</li>\n", escape_xml_text(b)));
        } else {
            html_body.push_str(&format!("<p>{}</p>\n", escape_xml_text(t)));
        }
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="vi">
<head>
<meta charset="utf-8">
<title>{title_esc}</title>
<style>
  body {{ font-family: "Segoe UI", Arial, sans-serif; color: #1f2937; line-height: 1.65; max-width: 820px; margin: 36px auto; padding: 0 24px; }}
  h1 {{ font-size: 22px; color: #0f172a; border-bottom: 2px solid #6366f1; padding-bottom: 6px; }}
  h2 {{ font-size: 17px; color: #312e81; margin-top: 20px; }}
  h3 {{ font-size: 14px; color: #4338ca; margin-top: 14px; }}
  p, li {{ font-size: 14px; margin: 5px 0; }}
  li {{ margin-left: 18px; }}
</style>
</head>
<body>
{html_body}
</body>
</html>"#,
        title_esc = escape_xml_text(title)
    )
}

fn locate_msedge_exe() -> Option<PathBuf> {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    candidates
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

pub fn write_exported_file(
    target_dir: &Path,
    raw_filename: &str,
    content: &str,
    format: ExportFormat,
) -> Result<PathBuf, String> {
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("Không tạo được thư mục xuất file: {e}"))?;
    let safe_name = sanitize_export_filename(raw_filename, format);
    let out_path = target_dir.join(&safe_name);

    match format {
        ExportFormat::Markdown | ExportFormat::Text => {
            std::fs::write(&out_path, content.as_bytes())
                .map_err(|e| format!("Lỗi ghi tệp {}: {e}", out_path.display()))?;
        }
        ExportFormat::Csv => {
            let mut data = vec![0xEF, 0xBB, 0xBF]; // UTF-8 BOM for clean Vietnamese Excel import
            data.extend_from_slice(content.as_bytes());
            std::fs::write(&out_path, data)
                .map_err(|e| format!("Lỗi ghi tệp CSV {}: {e}", out_path.display()))?;
        }
        ExportFormat::Json => {
            let formatted = if let Ok(v) = serde_json::from_str::<serde_json::Value>(content.trim())
            {
                serde_json::to_string_pretty(&v).unwrap_or_else(|_| content.to_string())
            } else {
                serde_json::to_string_pretty(&serde_json::json!({ "content": content }))
                    .unwrap_or_else(|_| content.to_string())
            };
            std::fs::write(&out_path, formatted.as_bytes())
                .map_err(|e| format!("Lỗi ghi tệp JSON {}: {e}", out_path.display()))?;
        }
        ExportFormat::Html => {
            let html = build_styled_html(&safe_name, content);
            std::fs::write(&out_path, html.as_bytes())
                .map_err(|e| format!("Lỗi ghi tệp HTML {}: {e}", out_path.display()))?;
        }
        ExportFormat::Docx => {
            let bytes = build_docx_bytes(content)?;
            std::fs::write(&out_path, &bytes)
                .map_err(|e| format!("Lỗi ghi tệp Word (.docx) {}: {e}", out_path.display()))?;
        }
        ExportFormat::Pdf => {
            let edge = locate_msedge_exe().ok_or_else(|| {
                "Không tìm thấy Microsoft Edge trên máy để render PDF Unicode tiếng Việt — hãy chọn xuất sang .docx hoặc .html."
                    .to_string()
            })?;
            let html_temp = target_dir.join(format!("{safe_name}.print.html"));
            let html = build_styled_html(&safe_name, content);
            std::fs::write(&html_temp, html.as_bytes())
                .map_err(|e| format!("Lỗi ghi HTML tạm để in PDF: {e}"))?;
            let url_arg = format!(
                "file:///{}",
                html_temp.to_string_lossy().replace('\\', "/")
            );
            let status = Command::new(edge)
                .arg("--headless=new")
                .arg("--disable-gpu")
                .arg("--no-pdf-header-footer")
                .arg(format!("--print-to-pdf={}", out_path.display()))
                .arg(url_arg)
                .status()
                .map_err(|e| format!("Không chạy được Microsoft Edge headless xuất PDF: {e}"))?;
            if !status.success() || !out_path.is_file() {
                return Err(
                    "Xuất PDF qua Edge không thành công — hãy thử xuất định dạng .docx hoặc .html."
                        .to_string(),
                );
            }
        }
    }

    Ok(out_path)
}

#[allow(dead_code)]
pub fn write_exported_binary_copy(src: &Path, dst: &Path) -> Result<(), String> {
    let mut r = std::fs::File::open(src)
        .map_err(|e| format!("Không mở được tệp nguồn {}: {e}", src.display()))?;
    let mut w = std::fs::File::create(dst)
        .map_err(|e| format!("Không tạo được tệp đích {}: {e}", dst.display()))?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf).map_err(|e| format!("Lỗi đọc tệp: {e}"))?;
        if n == 0 {
            break;
        }
        w.write_all(&buf[..n])
            .map_err(|e| format!("Lỗi ghi tệp: {e}"))?;
    }
    w.flush().map_err(|e| format!("Lỗi đồng bộ tệp: {e}"))?;
    let _ = Cursor::new(Vec::<u8>::new());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_export_filename_blocks_traversal_and_reserved() {
        assert_eq!(
            sanitize_export_filename("../../bao cao:thang?.docx", ExportFormat::Docx),
            "bao cao_thang_.docx"
        );
        assert_eq!(
            sanitize_export_filename("CON", ExportFormat::Csv),
            "CON_file.csv"
        );
        assert_eq!(
            sanitize_export_filename("report", ExportFormat::Markdown),
            "report.md"
        );
    }

    #[test]
    fn docx_roundtrip_writes_and_reads_vietnamese_unicode() {
        let sample = "# Báo cáo tháng 12\n- Doanh thu tăng 25%\n- Kiểm thử Tiếng Việt đầy đủ dấu á à ả ã ạ đ";
        let docx_bytes = build_docx_bytes(sample).expect("build docx");
        assert!(docx_bytes.starts_with(b"PK\x03\x04"));
        let extracted = extract_docx_text(&docx_bytes).expect("extract docx");
        assert!(extracted.contains("Báo cáo tháng 12"), "got: {extracted}");
        assert!(extracted.contains("• Doanh thu tăng 25%"));
        assert!(extracted.contains("Tiếng Việt đầy đủ dấu á à ả ã ạ đ"));
    }

    #[test]
    fn pdf_text_extractor_handles_flate_stream_and_tounicode_cmap() {
        let cmap_body = b"beginbfchar\n<0001> <0056>\n<0002> <0069>\n<0003> <1EC7>\n<0004> <0074>\nendbfchar\n";
        let mut content_real = Vec::new();
        let mut enc_cmap = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        enc_cmap.write_all(cmap_body).unwrap();
        let z_cmap = enc_cmap.finish().unwrap();

        let content_plain = b"BT /F1 12 Tf 72 720 Td <0001000200030004> Tj ET";
        let mut enc_cnt = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        enc_cnt.write_all(content_plain).unwrap();
        let z_cnt = enc_cnt.finish().unwrap();

        content_real.extend_from_slice(b"%PDF-1.4\n1 0 obj<</Filter/FlateDecode>>stream\n");
        content_real.extend_from_slice(&z_cmap);
        content_real.extend_from_slice(b"\nendstream endobj\n2 0 obj<</Filter/FlateDecode>>stream\n");
        content_real.extend_from_slice(&z_cnt);
        content_real.extend_from_slice(b"\nendstream endobj\n");

        let extracted = extract_pdf_text(&content_real);
        assert!(
            extracted.contains("Việt"),
            "PDF extractor should map Vietnamese /ToUnicode glyphs cleanly, got: {extracted:?}"
        );
    }

    #[test]
    fn chunk_text_splits_cleanly_at_line_boundaries() {
        let big = (0..120)
            .map(|i| format!("Dòng dữ liệu số {i}: nội dung tiếng Việt dài vừa phải"))
            .collect::<Vec<_>>()
            .join("\n");
        let chunks = chunk_text_preserving_paragraphs(&big, 800);
        assert!(chunks.len() >= 3);
        let rejoined = chunks.join("\n");
        assert!(rejoined.contains("Dòng dữ liệu số 0"));
        assert!(rejoined.contains("Dòng dữ liệu số 119"));
    }
}
