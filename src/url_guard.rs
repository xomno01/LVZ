//! Shared URL, SSRF IP, and Windows filename safety guards.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

const MAX_FILENAME_COMPONENT_CHARS: usize = 120;

const BLOCKED_NON_IMAGE_EXTENSIONS: &[&str] = &[
    // Video
    "mp4", "mov", "mkv", "webm", "avi", // Audio
    "mp3", "m4a", "aac", "ogg", "wav", "amr", // Archives & executables
    "pdf", "zip", "rar", "7z", "tar", "gz", "exe", "msi", "apk", "dmg",
    // Documents & text/web pages
    "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "csv", "json", "xml", "html", "htm",
    "php", "asp", "aspx",
];

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Returns `true` only if `u` is a well-formed `http://` or `https://` URL with a non-empty host
/// and contains no ASCII control characters or whitespace.
#[allow(dead_code)]
pub fn is_safe_http_url(u: &str) -> bool {
    let clean = u.trim();
    if clean.is_empty() {
        return false;
    }
    if clean
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return false;
    }
    // Reject scheme-relative / backslash / missing-authority forms like `http:foo` or `http:///x`
    // that WHATWG URL parsing might normalize loosely.
    let rest = if clean.len() >= 8 && clean[..8].eq_ignore_ascii_case("https://") {
        &clean[8..]
    } else if clean.len() >= 7 && clean[..7].eq_ignore_ascii_case("http://") {
        &clean[7..]
    } else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with('\\') {
        return false;
    }
    let Ok(parsed) = Url::parse(clean) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// Opens `u` in the system default web browser only after strict `http`/`https` validation.
#[allow(dead_code)]
pub fn open_safe_http_url(u: &str) -> Result<(), String> {
    let clean = u.trim();
    if !is_safe_http_url(clean) {
        return Err("Liên kết không hợp lệ (chỉ hỗ trợ http/https).".to_string());
    }
    webbrowser::open(clean).map_err(|e| format!("Không thể mở liên kết trong trình duyệt: {e}"))
}

/// Validates that `u` is a safe `http`/`https` URL that does not point to known non-image
/// file/video download hosts or non-image file extensions.
#[allow(dead_code)]
pub fn is_valid_image_url(u: &str) -> bool {
    let clean = u.trim();
    if !is_safe_http_url(clean) {
        return false;
    }
    let Ok(parsed) = Url::parse(clean) else {
        return false;
    };
    let Some(raw_host) = parsed.host_str() else {
        return false;
    };
    let host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host == "dlfl.vn"
        || host.ends_with(".dlfl.vn")
        || host == "dlmd.me"
        || host.ends_with(".dlmd.me")
        || host.contains("file-stal-")
        || host.contains("video-stal-")
    {
        return false;
    }

    // `parsed.path()` excludes query (`?`) and fragment (`#`).
    let path = parsed.path().trim_end_matches('/');
    if let Some(last_seg) = path.rsplit('/').next() {
        if let Some((_, ext)) = last_seg.rsplit_once('.') {
            let ext_lower = ext.to_ascii_lowercase();
            if BLOCKED_NON_IMAGE_EXTENSIONS.contains(&ext_lower.as_str()) {
                return false;
            }
        }
    }
    true
}

fn is_blocked_ssrf_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    // 0.0.0.0/8 ("this network", includes unspecified 0.0.0.0)
    if o[0] == 0 {
        return true;
    }
    if v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
    {
        return true;
    }
    // CGNAT / Shared Address Space: 100.64.0.0/10
    if o[0] == 100 && (o[1] & 0xC0) == 64 {
        return true;
    }
    // IETF Protocol Assignments: 192.0.0.0/24
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return true;
    }
    // Benchmarking: 198.18.0.0/15
    if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
        return true;
    }
    // Reserved / Future Use: 240.0.0.0/4
    if o[0] >= 240 {
        return true;
    }
    false
}

fn is_blocked_ssrf_v6(v6: Ipv6Addr) -> bool {
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
        return true;
    }
    // Unwrap IPv4-mapped IPv6 (`::ffff:a.b.c.d`) before checking IPv4 rules.
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_ssrf_v4(v4);
    }
    let segs = v6.segments();
    // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`): non-routable on public internet.
    if segs[0..6] == [0; 6] {
        return true;
    }
    // Unique Local Address (ULA): fc00::/7
    if (segs[0] & 0xFE00) == 0xFC00 {
        return true;
    }
    // Link-local unicast: fe80::/10
    if (segs[0] & 0xFFC0) == 0xFE80 {
        return true;
    }
    // Deprecated site-local: fec0::/10
    if (segs[0] & 0xFFC0) == 0xFEC0 {
        return true;
    }
    // Documentation: 2001:db8::/32
    if segs[0] == 0x2001 && segs[1] == 0x0DB8 {
        return true;
    }
    // Benchmarking: 2001:2::/48
    if segs[0] == 0x2001 && segs[1] == 0x0002 && segs[2] == 0x0000 {
        return true;
    }
    // Discard-only: 100::/64
    if segs[0] == 0x0100 && segs[1] == 0 && segs[2] == 0 && segs[3] == 0 {
        return true;
    }
    // Local-use NAT64: 64:ff9b:1::/48
    if segs[0] == 0x0064 && segs[1] == 0xFF9B && segs[2] == 0x0001 {
        return true;
    }
    // Well-known NAT64: 64:ff9b::/96 — inspect embedded IPv4 address.
    if segs[0] == 0x0064
        && segs[1] == 0xFF9B
        && segs[2] == 0
        && segs[3] == 0
        && segs[4] == 0
        && segs[5] == 0
    {
        let embedded = Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xFF) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xFF) as u8,
        );
        return is_blocked_ssrf_v4(embedded);
    }
    false
}

/// Returns `true` if `ip` belongs to a non-public, internal, loopback, link-local,
/// ULA, CGNAT, multicast, broadcast, unspecified, or documentation/benchmarking range.
#[allow(dead_code)]
pub fn is_blocked_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ssrf_v4(v4),
        IpAddr::V6(v6) => is_blocked_ssrf_v6(v6),
    }
}

/// Returns `true` if `name`'s base stem (before the first `.`) matches a Windows reserved
/// DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`), case-insensitively.
#[allow(dead_code)]
pub fn is_windows_reserved_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let stem = trimmed.split('.').next().unwrap_or("").trim_end();
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
}

/// Sanitizes a single filename component for safe Windows filesystem usage:
/// strips ASCII control characters (`0x00..=0x1F`, `0x7F`), forbidden Windows characters
/// (`<>:"/\|?*`), and trailing dots/spaces; prefixes `_` if the result is a Windows reserved
/// device name; caps length safely on Unicode `char` boundaries.
#[allow(dead_code)]
pub fn sanitize_filename_component(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_FILENAME_COMPONENT_CHARS));
    let mut count = 0usize;
    for ch in name.chars() {
        if ch.is_ascii_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            continue;
        }
        if count == 0 && ch == ' ' {
            continue;
        }
        if count >= MAX_FILENAME_COMPONENT_CHARS {
            break;
        }
        out.push(ch);
        count += 1;
    }
    let mut clean = out.trim_end_matches(['.', ' ']).to_string();
    if is_windows_reserved_name(&clean) {
        if clean.chars().count() >= MAX_FILENAME_COMPONENT_CHARS {
            clean = clean
                .chars()
                .take(MAX_FILENAME_COMPONENT_CHARS - 1)
                .collect::<String>()
                .trim_end_matches(['.', ' '])
                .to_string();
        }
        clean.insert(0, '_');
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn ip(s: &str) -> IpAddr {
        IpAddr::from_str(s).expect("valid test IP")
    }

    #[test]
    fn safe_http_url_accepts_valid_and_rejects_malformed_or_non_http() {
        assert!(is_safe_http_url("https://chat.zalo.me/"));
        assert!(is_safe_http_url("  http://example.com/a/b?x=1#top  "));
        assert!(is_safe_http_url("HTTPS://EXAMPLE.ORG:8443/path"));
        assert!(is_safe_http_url("https://[2606:4700:4700::1111]/ok"));

        // Malformed URLs (e.g. webbrowser non-hardened file:/// fallback vector)
        assert!(!is_safe_http_url("http://[bad"));
        assert!(!is_safe_http_url("https://"));
        assert!(!is_safe_http_url("http:///etc/passwd"));
        assert!(!is_safe_http_url("http:example.com"));
        assert!(!is_safe_http_url("http:\\\\example.com"));
        assert!(!is_safe_http_url(""));
        assert!(!is_safe_http_url("   "));

        // Non-HTTP schemes
        assert!(!is_safe_http_url("file:///C:/Windows/System32/cmd.exe"));
        assert!(!is_safe_http_url("javascript:alert(1)"));
        assert!(!is_safe_http_url("ms-msdt:/id"));
        assert!(!is_safe_http_url("ftp://example.com/file"));

        // Control chars and internal whitespace
        assert!(!is_safe_http_url("https://example.com/a b"));
        assert!(!is_safe_http_url("https://example.com/a\tb"));
        assert!(!is_safe_http_url("https://example.com/a\nb"));
        assert!(!is_safe_http_url("https://example.com/a\rb"));
        assert!(!is_safe_http_url("https://example.com/a\x00b"));
        assert!(!is_safe_http_url("https://example.com/a\x7fb"));
    }

    #[test]
    fn open_safe_http_url_rejects_invalid_without_spawning_browser() {
        let err = open_safe_http_url("file:///C:/Windows/notepad.exe").unwrap_err();
        assert!(err.contains("http/https"));
        assert!(open_safe_http_url("http://[bad").is_err());
        assert!(open_safe_http_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn valid_image_url_rejects_file_hosts_and_non_image_extensions() {
        // Valid images (with and without explicit extensions)
        assert!(is_valid_image_url("https://f21-zpg-r.zdn.vn/123/photo.jpg?v=1"));
        assert!(is_valid_image_url("https://f21-zpg-r.zdn.vn/123/photo.jxl"));
        assert!(is_valid_image_url("https://s120-ava-talk.zadn.vn/a/b/c/avatar"));
        assert!(is_valid_image_url(
            "https://cdn.example.com/v1.0/img.webp?next=video.mp4#frag.pdf"
        ));

        // Known non-image file-download hosts
        assert!(!is_valid_image_url("https://dlfl.vn/f/abc.jpg"));
        assert!(!is_valid_image_url("https://file-stal-14.dlfl.vn/gr/abc"));
        assert!(!is_valid_image_url("https://file-stal-9.zdn.vn/preview.png"));
        assert!(!is_valid_image_url("https://video-stal-3.zdn.vn/thumb.jpg"));
        assert!(!is_valid_image_url("https://dlmd.me/d/12345"));
        assert!(!is_valid_image_url("https://sub.dlmd.me/d/12345.png"));

        // Non-image extensions (case-insensitive, before ? and #)
        for bad in [
            "https://cdn.example.com/clip.mp4",
            "https://cdn.example.com/clip.MOV?token=1",
            "https://cdn.example.com/clip.mkv#t=10",
            "https://cdn.example.com/clip.webm",
            "https://cdn.example.com/clip.avi",
            "https://cdn.example.com/voice.mp3",
            "https://cdn.example.com/voice.m4a",
            "https://cdn.example.com/voice.aac",
            "https://cdn.example.com/voice.ogg",
            "https://cdn.example.com/voice.wav",
            "https://cdn.example.com/voice.amr",
            "https://cdn.example.com/doc.PDF?dl=1",
            "https://cdn.example.com/archive.zip",
            "https://cdn.example.com/archive.rar",
            "https://cdn.example.com/archive.7z",
            "https://cdn.example.com/archive.tar",
            "https://cdn.example.com/archive.tar.gz",
            "https://cdn.example.com/setup.exe",
            "https://cdn.example.com/setup.msi",
            "https://cdn.example.com/app.apk",
            "https://cdn.example.com/app.dmg",
            "https://cdn.example.com/a.doc",
            "https://cdn.example.com/a.docx",
            "https://cdn.example.com/a.xls",
            "https://cdn.example.com/a.xlsx",
            "https://cdn.example.com/a.ppt",
            "https://cdn.example.com/a.pptx",
            "https://cdn.example.com/a.txt",
            "https://cdn.example.com/a.csv",
            "https://cdn.example.com/a.json",
            "https://cdn.example.com/a.xml",
            "https://cdn.example.com/page.html",
            "https://cdn.example.com/page.htm",
            "https://cdn.example.com/index.php?img=1",
            "http://[bad/img.jpg",
        ] {
            assert!(!is_valid_image_url(bad), "expected reject for {bad}");
        }
    }

    #[test]
    fn ssrf_ip_blocks_private_special_and_mapped_ranges() {
        // Blocked IPv4
        for blocked in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "127.255.255.254",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.5",
            "203.0.113.9",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(
                is_blocked_ssrf_ip(ip(blocked)),
                "IPv4 {blocked} must be blocked"
            );
        }

        // Allowed public IPv4
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "42.112.213.10",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "198.17.255.255",
            "198.20.0.1",
        ] {
            assert!(
                !is_blocked_ssrf_ip(ip(allowed)),
                "Public IPv4 {allowed} must be allowed"
            );
        }

        // Blocked IPv6 & IPv4-mapped IPv6
        for blocked in [
            "::",
            "::1",
            "fe80::1",
            "febf::1234",
            "fc00::1",
            "fd12:3456:789a::1",
            "ff02::1",
            "2001:db8::1",
            "2001:2::1",
            "100::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
            "::ffff:169.254.169.254",
            "::ffff:192.168.0.1",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::8.8.8.8",
            "::127.0.0.1",
        ] {
            assert!(
                is_blocked_ssrf_ip(ip(blocked)),
                "IPv6 {blocked} must be blocked"
            );
        }

        // Allowed public IPv6 & public IPv4-mapped IPv6
        for allowed in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
            "::ffff:1.1.1.1",
            "64:ff9b::1.1.1.1",
        ] {
            assert!(
                !is_blocked_ssrf_ip(ip(allowed)),
                "Public IPv6 {allowed} must be allowed"
            );
        }
    }

    #[test]
    fn windows_reserved_names_match_case_insensitively_before_dot() {
        for reserved in [
            "CON",
            "con",
            "Prn",
            "AUX.txt",
            "nul.tar.gz",
            "COM1",
            "com9.png",
            "LPT1",
            "lpt9.dat",
            "  NUL  ",
            "CON   .txt",
        ] {
            assert!(
                is_windows_reserved_name(reserved),
                "{reserved} must be reserved"
            );
        }
        for safe in ["", ".", "..", "COM0", "LPT0", "CON1", "NULL", "CONSOLE", "my_con.png"] {
            assert!(
                !is_windows_reserved_name(safe),
                "{safe} must NOT be reserved"
            );
        }
    }

    #[test]
    fn sanitize_filename_component_handles_controls_forbidden_reserved_and_unicode_cap() {
        assert_eq!(sanitize_filename_component("photo_01.png"), "photo_01.png");
        assert_eq!(
            sanitize_filename_component("a<b>c:d\"e/f\\g|h?i*j\x00\x01\x1f\x7f.png"),
            "abcdefghij.png"
        );
        assert_eq!(sanitize_filename_component("  report.pdf...  "), "report.pdf");
        assert_eq!(sanitize_filename_component("CON"), "_CON");
        assert_eq!(sanitize_filename_component("con.png"), "_con.png");
        assert_eq!(sanitize_filename_component("lpt4... "), "_lpt4");
        assert_eq!(sanitize_filename_component(".."), "");
        assert_eq!(sanitize_filename_component("???***"), "");

        // Unicode multibyte boundary cap must never panic and stays within bound
        let long_unicode = "Ảnh_Tiếng_Việt_🚀".repeat(30);
        let capped = sanitize_filename_component(&long_unicode);
        assert!(capped.chars().count() <= MAX_FILENAME_COMPONENT_CHARS);
        assert!(!capped.is_empty());

        let long_reserved = format!("CON.{}", "a".repeat(200));
        let capped_reserved = sanitize_filename_component(&long_reserved);
        assert!(capped_reserved.starts_with("_CON."));
        assert!(capped_reserved.chars().count() <= MAX_FILENAME_COMPONENT_CHARS);
    }
}
