//! Pure Web Mercator Slippy Map helpers, location URL/coordinate parsing, and Nominatim parser.

use crate::models::PlaceHit;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct MapCoords {
    pub lat: f64,
    pub lon: f64,
    pub label: String,
}

pub fn is_valid_lat_lon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-85.051_128_78..=85.051_128_78).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

pub fn parse_lat_lon_pair(raw: &str) -> Option<(f64, f64)> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '"' | '\''));
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = if trimmed.contains(',') {
        trimmed.split(',').collect()
    } else {
        trimmed.split_whitespace().collect()
    };
    if parts.len() < 2 {
        return None;
    }
    fn clean_num(s: &str) -> &str {
        s.trim()
            .trim_end_matches(['z', 'Z', ',', ';', ')', '°'])
            .trim_start_matches('(')
    }
    let lat = clean_num(parts[0]).parse::<f64>().ok()?;
    let lon = clean_num(parts[1]).parse::<f64>().ok()?;
    is_valid_lat_lon(lat, lon).then_some((lat, lon))
}

fn is_valid_google_tld_suffix(rest: &str) -> bool {
    let labels: Vec<&str> = rest.split('.').collect();
    if labels.is_empty() || labels.len() > 2 {
        return false;
    }
    if !labels
        .iter()
        .all(|l| !l.is_empty() && l.len() <= 6 && l.bytes().all(|b| b.is_ascii_alphabetic()))
    {
        return false;
    }
    labels.len() == 1 || matches!(labels[0], "co" | "com")
}

fn is_known_map_host(host: &str, path: &str) -> bool {
    let h = host.trim_end_matches('.');
    if h == "goo.gl"
        || h == "maps.app.goo.gl"
        || h == "osm.org"
        || h == "www.osm.org"
        || h == "openstreetmap.org"
        || h.ends_with(".openstreetmap.org")
    {
        return true;
    }
    if let Some(rest) = h
        .strip_prefix("maps.google.")
        .or_else(|| h.strip_prefix("www.maps.google."))
    {
        if is_valid_google_tld_suffix(rest) {
            return true;
        }
    }
    if path == "/maps" || path.starts_with("/maps/") {
        if let Some(rest) = h
            .strip_prefix("google.")
            .or_else(|| h.strip_prefix("www.google."))
        {
            if is_valid_google_tld_suffix(rest) {
                return true;
            }
        }
    }
    false
}

fn coords_from_map_url(raw_url: &str, require_map_host: bool) -> Option<(f64, f64)> {
    let u = url::Url::parse(raw_url.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    if require_map_host {
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        let path = u.path().to_ascii_lowercase();
        if !is_known_map_host(&host, &path) {
            return None;
        }
    }

    let mut mlat: Option<f64> = None;
    let mut mlon: Option<f64> = None;
    for (k, v) in u.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if matches!(kl.as_str(), "q" | "ll" | "center" | "sll") {
            if let Some(pair) = parse_lat_lon_pair(&v) {
                return Some(pair);
            }
        } else if kl == "mlat" {
            mlat = v.trim().parse::<f64>().ok();
        } else if kl == "mlon" {
            mlon = v.trim().parse::<f64>().ok();
        }
    }
    if let (Some(la), Some(lo)) = (mlat, mlon) {
        if is_valid_lat_lon(la, lo) {
            return Some((la, lo));
        }
    }

    if let Some(at_idx) = u.path().find('@') {
        let after = &u.path()[at_idx + 1..];
        if let Some(pair) = parse_lat_lon_pair(after) {
            return Some(pair);
        }
    }

    if let Some(frag) = u.fragment() {
        let map_spec = frag.strip_prefix("map=").unwrap_or(frag);
        let segs: Vec<&str> = map_spec.split('/').collect();
        if segs.len() >= 3 {
            if let (Ok(la), Ok(lo)) = (segs[1].trim().parse::<f64>(), segs[2].trim().parse::<f64>()) {
                if is_valid_lat_lon(la, lo) {
                    return Some((la, lo));
                }
            }
        }
    }

    None
}

fn clean_location_label(content: &str, lat: f64, lon: f64) -> String {
    let first_line = content.lines().next().unwrap_or("").trim();
    let stripped = first_line
        .strip_prefix("[Vị trí]")
        .or_else(|| first_line.strip_prefix("[vị trí]"))
        .unwrap_or(first_line)
        .trim();
    if stripped.is_empty()
        || stripped == "──"
        || stripped.starts_with("http://")
        || stripped.starts_with("https://")
        || stripped.eq_ignore_ascii_case("Google Maps")
        || parse_lat_lon_pair(stripped).is_some()
    {
        format!("{lat:.5}, {lon:.5}")
    } else {
        stripped.to_string()
    }
}

pub fn extract_map_coords(msg_type: &str, content: &str, file_url: &str) -> Option<MapCoords> {
    let is_loc_type = msg_type == "chat.location.new";
    if !file_url.trim().is_empty() {
        if let Some((lat, lon)) = coords_from_map_url(file_url, !is_loc_type) {
            return Some(MapCoords {
                lat,
                lon,
                label: clean_location_label(content, lat, lon),
            });
        }
    }

    for token in content.split_whitespace() {
        let tok = token.trim_matches(|c: char| matches!(c, '<' | '>' | '"' | '\'' | ',' | ';'));
        if (tok.starts_with("https://") || tok.starts_with("http://"))
            && tok != file_url.trim()
        {
            if let Some((lat, lon)) = coords_from_map_url(tok, !is_loc_type) {
                return Some(MapCoords {
                    lat,
                    lon,
                    label: clean_location_label(content, lat, lon),
                });
            }
        }
    }

    if is_loc_type {
        for line in content.lines() {
            let candidate = line.rsplit(':').next().unwrap_or(line);
            if let Some((lat, lon)) = parse_lat_lon_pair(candidate) {
                return Some(MapCoords {
                    lat,
                    lon,
                    label: clean_location_label(content, lat, lon),
                });
            }
        }
    }

    None
}

pub fn lat_lon_to_tile_xy(lat: f64, lon: f64, zoom: u8) -> (i32, i32, f32, f32) {
    let z = zoom.min(19);
    let clamped_lat = lat.clamp(-85.051_128_78, 85.051_128_78);
    let clamped_lon = lon.clamp(-180.0, 180.0);
    let n = (1u32 << z) as f64;
    let x_f = ((clamped_lon + 180.0) / 360.0 * n).clamp(0.0, n - 1e-9);
    let lat_rad = clamped_lat.to_radians();
    let y_f = ((1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / std::f64::consts::PI) / 2.0 * n)
        .clamp(0.0, n - 1e-9);
    let tx = x_f.floor() as i32;
    let ty = y_f.floor() as i32;
    let px = ((x_f - tx as f64) * 256.0) as f32;
    let py = ((y_f - ty as f64) * 256.0) as f32;
    (tx, ty, px, py)
}

pub fn tile_xy_to_lat_lon(tile_x_f: f64, tile_y_f: f64, zoom: u8) -> (f64, f64) {
    let z = zoom.min(19);
    let n = (1u32 << z) as f64;
    let lon = (tile_x_f / n * 360.0 - 180.0).clamp(-180.0, 180.0);
    let merc_n = std::f64::consts::PI - 2.0 * std::f64::consts::PI * (tile_y_f / n);
    let lat = merc_n
        .sinh()
        .atan()
        .to_degrees()
        .clamp(-85.051_128_78, 85.051_128_78);
    (lat, lon)
}

pub fn osm_tile_url(zoom: u8, x: i32, y: i32) -> String {
    let z = zoom.min(19);
    let n = 1i32 << z;
    let wx = x.rem_euclid(n);
    let cy = y.clamp(0, n - 1);
    format!("https://tile.openstreetmap.org/{z}/{wx}/{cy}.png")
}

/// Computes inclusive `(dx_min, dx_max, dy_min, dy_max)` 256×256 tile offset bounds around the
/// center tile so any resizable map viewport is completely covered without blank side bands.
pub fn visible_tile_offset_bounds(
    viewport_w: f32,
    viewport_h: f32,
    center_px: f32,
    center_py: f32,
) -> (i32, i32, i32, i32) {
    let half_w = viewport_w.max(0.0) * 0.5;
    let half_h = viewport_h.max(0.0) * 0.5;
    let cpx = center_px.clamp(0.0, 256.0);
    let cpy = center_py.clamp(0.0, 256.0);
    let dx_min = (((cpx - half_w) / 256.0).floor() as i32).clamp(-16, 0);
    let dx_max = (((cpx + half_w) / 256.0).ceil() as i32).clamp(0, 16);
    let dy_min = (((cpy - half_h) / 256.0).floor() as i32).clamp(-16, 0);
    let dy_max = (((cpy + half_h) / 256.0).ceil() as i32).clamp(0, 16);
    (dx_min, dx_max, dy_min, dy_max)
}

/// Computes the shortest signed horizontal tile delta between `marker_tile_x` and `center_tile_x`,
/// wrapped cleanly across the ±180° antimeridian into `[-2^z / 2, 2^z / 2]`.
pub fn wrapped_tile_delta_x(marker_tile_x: f64, center_tile_x: f64, zoom: u8) -> f64 {
    let n = (1u32 << zoom.min(19)) as f64;
    let half = n * 0.5;
    let mut dx = (marker_tile_x - center_tile_x).rem_euclid(n);
    if dx > half {
        dx -= n;
    }
    dx
}

pub fn google_maps_url(lat: f64, lon: f64) -> String {
    format!("https://maps.google.com/?q={lat:.6},{lon:.6}")
}

pub fn osm_web_url(lat: f64, lon: f64, zoom: u8) -> String {
    let z = zoom.min(19);
    format!("https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}#map={z}/{lat:.6}/{lon:.6}")
}

pub fn parse_nominatim_json(body: &str) -> Vec<PlaceHit> {
    let Ok(arr) = serde_json::from_str::<Vec<Value>>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let display_name = item
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if display_name.is_empty() {
            continue;
        }
        let parse_coord = |key: &str| {
            item.get(key).and_then(|v| {
                v.as_str()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .or_else(|| v.as_f64())
            })
        };
        let (Some(lat), Some(lon)) = (parse_coord("lat"), parse_coord("lon")) else {
            continue;
        };
        if is_valid_lat_lon(lat, lon) {
            out.push(PlaceHit {
                display_name,
                lat,
                lon,
            });
            if out.len() >= 10 {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        extract_map_coords, google_maps_url, lat_lon_to_tile_xy, osm_tile_url, osm_web_url,
        parse_lat_lon_pair, parse_nominatim_json, tile_xy_to_lat_lon, visible_tile_offset_bounds,
        wrapped_tile_delta_x,
    };

    #[test]
    fn slippy_tile_roundtrip_hcmc_and_hanoi() {
        for (lat, lon, zoom) in [(10.7769, 106.7009, 15u8), (21.0285, 105.8542, 14u8)] {
            let (tx, ty, px, py) = lat_lon_to_tile_xy(lat, lon, zoom);
            let x_f = tx as f64 + (px as f64 / 256.0);
            let y_f = ty as f64 + (py as f64 / 256.0);
            let (rt_lat, rt_lon) = tile_xy_to_lat_lon(x_f, y_f, zoom);
            assert!((rt_lat - lat).abs() < 1e-4, "lat mismatch: {rt_lat} vs {lat}");
            assert!((rt_lon - lon).abs() < 1e-4, "lon mismatch: {rt_lon} vs {lon}");
        }
        assert_eq!(
            osm_tile_url(4, -1, 20),
            "https://tile.openstreetmap.org/4/15/15.png"
        );
        assert_eq!(
            google_maps_url(10.7769, 106.7009),
            "https://maps.google.com/?q=10.776900,106.700900"
        );
        assert_eq!(
            osm_web_url(10.7769, 106.7009, 15),
            "https://www.openstreetmap.org/?mlat=10.776900&mlon=106.700900#map=15/10.776900/106.700900"
        );
    }

    #[test]
    fn extract_map_coords_handles_google_maps_osm_and_raw_pairs() {
        let gmaps = extract_map_coords(
            "chat.location.new",
            "[Vị trí] Chợ Bến Thành",
            "https://maps.google.com/?q=10.7721,106.6983",
        )
        .expect("google maps query parses");
        assert_eq!(gmaps.label, "Chợ Bến Thành");
        assert!((gmaps.lat - 10.7721).abs() < 1e-6);
        assert!((gmaps.lon - 106.6983).abs() < 1e-6);

        let osm = extract_map_coords(
            "webchat",
            "Hồ Gươm https://www.openstreetmap.org/#map=16/21.0287/105.8524",
            "",
        )
        .expect("osm hash parses");
        assert!((osm.lat - 21.0287).abs() < 1e-6);
        assert!((osm.lon - 105.8524).abs() < 1e-6);

        let gpath = extract_map_coords(
            "chat.recommended",
            "Địa điểm hẹn\n──\nGoogle Maps",
            "https://www.google.com/maps/@10.801234,106.654321,17z",
        )
        .expect("google @ path parses");
        assert_eq!(gpath.label, "Địa điểm hẹn");
        assert!((gpath.lat - 10.801234).abs() < 1e-6);

        assert!(extract_map_coords("webchat", "hello world", "https://example.com/?q=10.7,106.7").is_none());
        assert_eq!(parse_lat_lon_pair("10.7769 106.7009"), Some((10.7769, 106.7009)));
        assert_eq!(parse_lat_lon_pair("95.0, 200.0"), None);
    }

    #[test]
    fn parse_nominatim_json_extracts_valid_places_and_drops_bad_coords() {
        let raw = r#"[
            {"display_name": "Chợ Bến Thành, TP.HCM", "lat": "10.7721", "lon": "106.6983"},
            {"display_name": "Invalid North Pole", "lat": "91.0", "lon": "10.0"},
            {"display_name": "", "lat": "10.0", "lon": "106.0"},
            {"display_name": "Hồ Hoàn Kiếm, Hà Nội", "lat": 21.0287, "lon": 105.8524}
        ]"#;
        let hits = parse_nominatim_json(raw);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].display_name, "Chợ Bến Thành, TP.HCM");
        assert_eq!(hits[1].display_name, "Hồ Hoàn Kiếm, Hà Nội");
    }

    #[test]
    fn visible_tile_bounds_scale_with_viewport_and_cover_edges() {
        let (dx_min, dx_max, dy_min, dy_max) = visible_tile_offset_bounds(1600.0, 900.0, 128.0, 64.0);
        assert!(dx_min <= -3 && dx_max >= 3, "wide viewport needs >=7 columns: ({dx_min}..={dx_max})");
        assert!(dy_min <= -2 && dy_max >= 2, "tall viewport needs >=5 rows: ({dy_min}..={dy_max})");
        // Verify full viewport coverage
        let vc_x = 800.0_f32;
        let base_x = vc_x - 128.0;
        assert!(base_x + dx_min as f32 * 256.0 <= 0.0);
        assert!(base_x + (dx_max + 1) as f32 * 256.0 >= 1600.0);

        // Extreme dimensions remain bounded so tile loop can never stall
        let (c_dx_min, c_dx_max, c_dy_min, c_dy_max) =
            visible_tile_offset_bounds(100_000.0, 100_000.0, 128.0, 128.0);
        assert_eq!((c_dx_min, c_dx_max, c_dy_min, c_dy_max), (-16, 16, -16, 16));
    }

    #[test]
    fn wrapped_tile_delta_handles_antimeridian_both_directions() {
        let zoom = 4u8;
        let (cx_e, _, cpx_e, _) = lat_lon_to_tile_xy(0.0, 179.0, zoom);
        let (mx_w, _, mpx_w, _) = lat_lon_to_tile_xy(0.0, -179.0, zoom);
        let ctx_e = cx_e as f64 + cpx_e as f64 / 256.0;
        let mtx_w = mx_w as f64 + mpx_w as f64 / 256.0;
        // 179°W is 2° EAST of 179°E -> small positive tile delta
        let east_dx = wrapped_tile_delta_x(mtx_w, ctx_e, zoom);
        let expected_two_deg = (2.0 / 360.0) * (1u32 << zoom) as f64;
        assert!(
            (east_dx - expected_two_deg).abs() < 1e-3,
            "expected +{expected_two_deg}, got {east_dx}"
        );

        // Reverse: 179°E is 2° WEST of 179°W -> small negative tile delta
        let west_dx = wrapped_tile_delta_x(ctx_e, mtx_w, zoom);
        assert!(
            (west_dx + expected_two_deg).abs() < 1e-3,
            "expected -{expected_two_deg}, got {west_dx}"
        );

        // Non-wrapping delta stays unchanged
        let normal = wrapped_tile_delta_x(10.5, 10.0, zoom);
        assert!((normal - 0.5).abs() < 1e-6);
    }

    #[test]
    fn extract_map_coords_rejects_spoofed_map_host_substrings() {
        assert!(
            extract_map_coords(
                "webchat",
                "check https://evil-openstreetmap.org/#map=15/10.77/106.70",
                ""
            )
            .is_none()
        );
        assert!(
            extract_map_coords(
                "webchat",
                "check https://maps.google.evil.net/?q=10.77,106.70",
                ""
            )
            .is_none()
        );
        assert!(
            extract_map_coords(
                "webchat",
                "check https://maps.google.com.vn/?q=10.77,106.70",
                ""
            )
            .is_some()
        );
    }
}
