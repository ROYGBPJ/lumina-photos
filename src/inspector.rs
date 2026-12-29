//! Deep file inspection (3uViewer-style inspector sidebar).
//!
//! Collects EXIF, XMP, MakerNotes, colour space / bit depth, Live Photo pairing, animation
//! timing and MD5 / SHA-256 checksums off the UI thread, then renders them in the sidebar.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{Color32, RichText, Stroke};
use exif::{In, Tag, Value as ExifValue};
use md5::Md5;
use sha2::{Digest, Sha256};

use crate::decoder::{Animation, ImageMeta};
use crate::live_photo::{LivePhoto, LiveSource};

// ---------------------------------------------------------------------------------------------
// Colour palette (matches the dark viewer chrome)
// ---------------------------------------------------------------------------------------------

const PANEL_BG: Color32 = Color32::from_rgb(17, 18, 22);
const CARD_BG: Color32 = Color32::from_rgb(26, 27, 33);
const CARD_BORDER: Color32 = Color32::from_rgb(45, 47, 56);
const TEXT: Color32 = Color32::from_rgb(238, 240, 245);
const MUTED: Color32 = Color32::from_rgb(152, 158, 172);
const ACCENT: Color32 = Color32::from_rgb(96, 196, 255);
const LIVE_RED: Color32 = Color32::from_rgb(255, 84, 112);
const GOOD: Color32 = Color32::from_rgb(96, 220, 150);

// ---------------------------------------------------------------------------------------------
// Inspector data model
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ExifEntry {
    pub group: String,
    pub tag: String,
    pub description: String,
    pub value: String,
}

#[derive(Clone, Debug, Default)]
pub struct ExifSummary {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub focal_length: Option<String>,
    pub focal_length_35mm: Option<String>,
    pub aperture: Option<String>,
    pub shutter: Option<String>,
    pub iso: Option<String>,
    pub exposure_bias: Option<String>,
    pub flash: Option<String>,
    pub date_taken: Option<String>,
    pub white_balance: Option<String>,
    pub exposure_program: Option<String>,
    pub metering_mode: Option<String>,
    pub software: Option<String>,
    pub artist: Option<String>,
    pub copyright: Option<String>,
    pub body_serial: Option<String>,
    pub lens_serial: Option<String>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
    pub gps_text: Option<String>,
    pub gps_altitude: Option<String>,
    pub gps_link: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct MakerNoteData {
    pub present: bool,
    pub byte_len: usize,
    pub ascii_fields: Vec<String>,
    pub utf16_fields: Vec<String>,
    pub hex_preview: String,
    pub raw_bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct XmpData {
    pub present: bool,
    pub packet_bytes: usize,
    pub fields: Vec<(String, String)>,
    pub raw: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Checksums {
    pub md5: Option<String>,
    pub sha256: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct LiveInfo {
    pub is_live: bool,
    pub status: String,
    pub source: String,
    pub video_name: Option<String>,
    pub duration: Option<String>,
    pub timestamp: Option<String>,
    pub marker: Option<String>,
    pub video_size: Option<String>,
}

#[derive(Clone, Debug)]
pub struct AnimFrameInfo {
    pub index: usize,
    pub delay_ms: u32,
    pub disposal: String,
}

#[derive(Clone, Debug, Default)]
pub struct AnimationInfo {
    pub format: String,
    pub frame_count: usize,
    pub avg_fps: f32,
    pub total_ms: u64,
    pub loop_label: String,
    pub frames: Vec<AnimFrameInfo>,
}

impl AnimationInfo {
    pub fn from_animation(anim: &Animation) -> Self {
        Self {
            format: anim.format.clone(),
            frame_count: anim.frames.len(),
            avg_fps: anim.average_fps(),
            total_ms: anim.total_duration_ms(),
            loop_label: anim.loop_label(),
            frames: anim
                .frames
                .iter()
                .enumerate()
                .map(|(i, f)| AnimFrameInfo {
                    index: i + 1,
                    delay_ms: f.delay_ms,
                    disposal: f.disposal.label().to_string(),
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct InspectorData {
    pub file_name: String,
    pub path: String,
    pub extension: String,
    pub format_label: String,
    pub file_size: u64,
    pub modified: Option<String>,
    pub created: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_depth: Option<u8>,
    pub color_model: Option<String>,
    pub color_space: Option<String>,
    pub icc_profile: Option<String>,
    pub decoder: Option<String>,
    pub orientation: Option<u8>,
    pub exif_status: String,
    pub exif: Vec<ExifEntry>,
    pub summary: ExifSummary,
    pub maker_note: MakerNoteData,
    pub xmp: XmpData,
    pub live: LiveInfo,
    pub animation: Option<AnimationInfo>,
    pub checksums: Checksums,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------------------------
// Small formatting helpers
// ---------------------------------------------------------------------------------------------

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else if value >= 10.0 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn format_system_time_utc(time: SystemTime) -> String {
    let secs = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

fn clean_text(input: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(input.len().min(max_chars * 2));
    let mut last_was_space = false;
    for ch in input.chars() {
        let ch = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };
        if ch == ' ' {
            if last_was_space {
                continue;
            }
            last_was_space = true;
        } else {
            last_was_space = false;
        }
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn trim_float(value: f64, decimals: usize) -> String {
    let s = format!("{value:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

fn format_shutter(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "—".into();
    }
    if seconds >= 0.5 {
        format!("{} s", trim_float(seconds, 2))
    } else {
        let denom = (1.0 / seconds).round() as u64;
        format!("1/{denom} s")
    }
}

fn format_aperture(value: f64) -> String {
    format!("f/{}", trim_float(value, 1))
}

fn format_focal(value: f64) -> String {
    format!("{} mm", trim_float(value, 1))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_dump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (row, chunk) in bytes.chunks(16).enumerate() {
        out.push_str(&format!("{:04X}  ", row * 16));
        for i in 0..16 {
            if let Some(b) = chunk.get(i) {
                out.push_str(&format!("{b:02X} "));
            } else {
                out.push_str("   ");
            }
            if i == 7 {
                out.push(' ');
            }
        }
        out.push(' ');
        for &b in chunk {
            out.push(if (0x20..=0x7e).contains(&b) { b as char } else { '.' });
        }
        out.push('\n');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// EXIF parsing
// ---------------------------------------------------------------------------------------------

fn raw_tag_bytes(value: &ExifValue) -> Option<&[u8]> {
    match value {
        ExifValue::Undefined(bytes, _) => Some(bytes.as_slice()),
        ExifValue::Byte(bytes) => Some(bytes.as_slice()),
        _ => None,
    }
}

fn raw_value_f64(value: &ExifValue) -> Option<f64> {
    match value {
        ExifValue::Rational(v) => v.first().map(|r| r.to_f64()),
        ExifValue::SRational(v) => v.first().map(|r| r.to_f64()),
        ExifValue::Short(v) => v.first().map(|&x| x as f64),
        ExifValue::Long(v) => v.first().map(|&x| x as f64),
        ExifValue::SShort(v) => v.first().map(|&x| x as f64),
        ExifValue::SLong(v) => v.first().map(|&x| x as f64),
        ExifValue::Float(v) => v.first().map(|&x| x as f64),
        ExifValue::Double(v) => v.first().copied(),
        _ => None,
    }
}

fn field_text(exif: &exif::Exif, tag: Tag) -> Option<String> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let raw = field.display_value().with_unit(exif).to_string();
    let cleaned = clean_text(&raw, 400);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn gps_dms_to_degrees(field: &exif::Field) -> Option<f64> {
    let (d, m, s) = match &field.value {
        ExifValue::Rational(v) if v.len() >= 3 => (v[0].to_f64(), v[1].to_f64(), v[2].to_f64()),
        ExifValue::SRational(v) if v.len() >= 3 => (v[0].to_f64(), v[1].to_f64(), v[2].to_f64()),
        _ => return None,
    };
    Some(d + m / 60.0 + s / 3600.0)
}

fn gps_ref_is_negative(exif: &exif::Exif, tag: Tag) -> bool {
    match exif.get_field(tag, In::PRIMARY).map(|f| &f.value) {
        Some(ExifValue::Ascii(values)) => values
            .first()
            .and_then(|v| v.first().copied())
            .map(|c| matches!(c, b'S' | b's' | b'W' | b'w'))
            .unwrap_or(false),
        _ => false,
    }
}

fn gps_coordinate(exif: &exif::Exif, tag: Tag, ref_tag: Tag) -> Option<f64> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let mut value = gps_dms_to_degrees(field)?;
    if gps_ref_is_negative(exif, ref_tag) {
        value = -value;
    }
    value.is_finite().then_some(value)
}

fn build_exif_entries(exif: &exif::Exif) -> Vec<ExifEntry> {
    let mut entries = Vec::new();
    for field in exif.fields() {
        let tag_name = field.tag.to_string();
        let description = field.tag.description().unwrap_or("").to_string();
        let value = if tag_name == "MakerNote" {
            match raw_tag_bytes(&field.value) {
                Some(bytes) => format!("<{} bytes — see MakerNotes>", bytes.len()),
                None => clean_text(&field.display_value().to_string(), 240),
            }
        } else {
            let raw = field.display_value().with_unit(exif).to_string();
            let cleaned = clean_text(&raw, 360);
            if cleaned.is_empty() {
                clean_text(&format!("{:?}", field.value), 240)
            } else {
                cleaned
            }
        };
        entries.push(ExifEntry {
            group: field.ifd_num.to_string(),
            tag: tag_name,
            description,
            value,
        });
    }
    entries
}

fn extract_maker_note(exif: &exif::Exif) -> MakerNoteData {
    let Some(field) = exif.get_field(Tag::MakerNote, In::PRIMARY) else {
        return MakerNoteData::default();
    };
    let Some(bytes) = raw_tag_bytes(&field.value) else {
        return MakerNoteData::default();
    };
    let mut ascii_fields = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for &b in bytes {
        if (0x20..=0x7e).contains(&b) {
            current.push(b);
        } else {
            push_ascii_candidate(&mut current, &mut ascii_fields);
        }
    }
    push_ascii_candidate(&mut current, &mut ascii_fields);

    // UTF-16LE strings (some maker notes store lens / owner names in Unicode).
    let mut utf16_fields = Vec::new();
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        let mut units: Vec<u16> = Vec::new();
        let mut j = i;
        while j + 1 < bytes.len() {
            let lo = bytes[j];
            let hi = bytes[j + 1];
            if hi == 0 && (0x20..=0x7e).contains(&lo) {
                units.push(lo as u16);
                j += 2;
            } else {
                break;
            }
        }
        if units.len() >= 4 {
            let text = String::from_utf16_lossy(&units);
            let cleaned = clean_text(&text, 80);
            if is_meaningful_string(&cleaned) && !ascii_fields.contains(&cleaned) {
                utf16_fields.push(cleaned);
            }
            i = j;
        } else {
            i += 1;
        }
    }
    utf16_fields.truncate(24);

    let preview_len = bytes.len().min(768);
    let mut preview = hex_dump(&bytes[..preview_len]);
    if bytes.len() > preview_len {
        preview.push_str(&format!(
            "… {} more bytes (use Copy full hex to inspect the whole block)",
            bytes.len() - preview_len
        ));
    }
    MakerNoteData {
        present: true,
        byte_len: bytes.len(),
        ascii_fields,
        utf16_fields,
        hex_preview: preview,
        raw_bytes: bytes.to_vec(),
    }
}

fn is_meaningful_string(text: &str) -> bool {
    let len = text.chars().count();
    if len < 4 {
        return false;
    }
    let alnum = text.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    alnum >= 3 && (alnum as f32 / len as f32) >= 0.55
}

fn push_ascii_candidate(current: &mut Vec<u8>, out: &mut Vec<String>) {
    if current.len() >= 4 {
        let text = String::from_utf8_lossy(current);
        let cleaned = clean_text(&text, 96);
        if is_meaningful_string(&cleaned) && !out.contains(&cleaned) && out.len() < 48 {
            out.push(cleaned);
        }
    }
    current.clear();
}

fn build_exif_summary(exif: &exif::Exif) -> ExifSummary {
    let mut s = ExifSummary {
        make: field_text(exif, Tag::Make),
        model: field_text(exif, Tag::Model),
        lens: field_text(exif, Tag::LensModel),
        software: field_text(exif, Tag::Software),
        artist: field_text(exif, Tag::Artist),
        copyright: field_text(exif, Tag::Copyright),
        date_taken: field_text(exif, Tag::DateTimeOriginal)
            .or_else(|| field_text(exif, Tag::DateTimeDigitized))
            .or_else(|| field_text(exif, Tag::DateTime)),
        flash: field_text(exif, Tag::Flash),
        white_balance: field_text(exif, Tag::WhiteBalance),
        exposure_program: field_text(exif, Tag::ExposureProgram),
        metering_mode: field_text(exif, Tag::MeteringMode),
        body_serial: field_text(exif, Tag::BodySerialNumber),
        lens_serial: field_text(exif, Tag::LensSerialNumber),
        ..Default::default()
    };

    if let Some(field) = exif.get_field(Tag::FocalLength, In::PRIMARY) {
        if let Some(v) = raw_value_f64(&field.value) {
            s.focal_length = Some(format_focal(v));
        }
    }
    if let Some(field) = exif.get_field(Tag::FocalLengthIn35mmFilm, In::PRIMARY) {
        if let Some(v) = field.value.get_uint(0) {
            s.focal_length_35mm = Some(format!("{v} mm"));
        }
    }
    if let Some(field) = exif.get_field(Tag::FNumber, In::PRIMARY) {
        if let Some(v) = raw_value_f64(&field.value) {
            s.aperture = Some(format_aperture(v));
        }
    }
    if let Some(field) = exif.get_field(Tag::ExposureTime, In::PRIMARY) {
        if let Some(v) = raw_value_f64(&field.value) {
            s.shutter = Some(format_shutter(v));
        }
    }
    if let Some(field) = exif
        .get_field(Tag::PhotographicSensitivity, In::PRIMARY)
        .or_else(|| exif.get_field(Tag::ISOSpeed, In::PRIMARY))
    {
        if let Some(iso) = field.value.get_uint(0) {
            s.iso = Some(format!("ISO {iso}"));
        }
    }
    if let Some(field) = exif.get_field(Tag::ExposureBiasValue, In::PRIMARY) {
        if let Some(v) = raw_value_f64(&field.value) {
            s.exposure_bias = Some(format!("{:+.2} EV", v));
        }
    }

    // GPS
    let lat = gps_coordinate(exif, Tag::GPSLatitude, Tag::GPSLatitudeRef);
    let lon = gps_coordinate(exif, Tag::GPSLongitude, Tag::GPSLongitudeRef);
    if let (Some(lat), Some(lon)) = (lat, lon) {
        if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
            s.gps_lat = Some(lat);
            s.gps_lon = Some(lon);
            s.gps_text = Some(format!(
                "{:.6}°, {:.6}°  ({:.4}° {}, {:.4}° {})",
                lat,
                lon,
                lat.abs(),
                if lat >= 0.0 { "N" } else { "S" },
                lon.abs(),
                if lon >= 0.0 { "E" } else { "W" }
            ));
            s.gps_altitude = field_text(exif, Tag::GPSAltitude);
            s.gps_link = Some(format!(
                "https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}#map=15/{lat:.6}/{lon:.6}"
            ));
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// XMP parsing
// ---------------------------------------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_xmp_text(bytes: &[u8]) -> Option<String> {
    for (start_marker, end_marker) in [
        (b"<x:xmpmeta".as_slice(), b"</x:xmpmeta>".as_slice()),
        (b"<rdf:RDF".as_slice(), b"</rdf:RDF>".as_slice()),
    ] {
        if let Some(start) = find_subslice(bytes, start_marker) {
            if let Some(rel_end) = find_subslice(&bytes[start..], end_marker) {
                let end = start + rel_end + end_marker.len();
                return Some(String::from_utf8_lossy(&bytes[start..end]).into_owned());
            }
        }
    }
    None
}

fn unescape_xml(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    input
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#10;", " ")
        .replace("&#13;", " ")
        .replace("&amp;", "&")
}

fn xmp_name_allowed(name: &str) -> bool {
    if name.len() < 3 || name.len() > 96 || !name.contains(':') {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("xmlns")
        || lower.starts_with("xml:")
        || lower.starts_with("rdf:about")
        || lower.starts_with("rdf:parsetype")
        || lower.starts_with("rdf:resource")
        || lower.starts_with("rdf:nodeid")
        || lower.starts_with("x:")
        || lower == "rdf:li"
    {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn is_xml_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':')
}

fn push_xmp_field(fields: &mut Vec<(String, String)>, name: &str, value: &str) {
    let value = clean_text(&unescape_xml(value), 600);
    if value.is_empty() || value.len() > 500 {
        return;
    }
    let name = name.trim().to_string();
    if !xmp_name_allowed(&name) {
        return;
    }
    if fields.iter().any(|(n, v)| *n == name && *v == value) {
        return;
    }
    if fields.len() < 160 {
        fields.push((name, value));
    }
}

fn parse_xmp_fields(xml: &str) -> Vec<(String, String)> {
    let mut fields: Vec<(String, String)> = Vec::new();
    let bytes = xml.as_bytes();
    let len = bytes.len();

    // 1) Attributes: prefix:Name="value"
    let mut i = 0usize;
    while i + 3 < len {
        let start_ok = (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_')
            && (i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || bytes[i - 1] == b'<');
        if start_ok {
            let mut j = i;
            while j < len && is_xml_name_char(bytes[j]) {
                j += 1;
            }
            let name = &xml[i..j];
            let mut k = j;
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < len && bytes[k] == b'=' {
                k += 1;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && (bytes[k] == b'"' || bytes[k] == b'\'') {
                    let quote = bytes[k];
                    let value_start = k + 1;
                    if let Some(rel) = bytes[value_start..].iter().position(|&b| b == quote) {
                        let value = &xml[value_start..value_start + rel];
                        if !value.contains('<') {
                            push_xmp_field(&mut fields, name, value);
                        }
                        i = value_start + rel + 1;
                        continue;
                    }
                }
            }
            i = j.max(i + 1);
            continue;
        }
        i += 1;
    }

    // 2) Leaf elements: <prefix:Name>text</prefix:Name>
    let mut i = 0usize;
    while i + 3 < len {
        let Some(rel) = xml[i..].find('<') else {
            break;
        };
        let lt = i + rel;
        let after = lt + 1;
        if after >= len {
            break;
        }
        match bytes[after] {
            b'/' | b'?' | b'!' => {
                // Skip comments / closing tags quickly.
                if xml[after..].starts_with("!--") {
                    if let Some(end) = xml[after + 3..].find("-->") {
                        i = after + 3 + end + 3;
                        continue;
                    }
                    break;
                }
                if let Some(gt) = xml[after..].find('>') {
                    i = after + gt + 1;
                } else {
                    break;
                }
                continue;
            }
            _ => {}
        }
        let mut j = after;
        while j < len && is_xml_name_char(bytes[j]) {
            j += 1;
        }
        let name = &xml[after..j];
        let Some(gt_rel) = xml[j..].find('>') else {
            break;
        };
        let gt = j + gt_rel;
        let self_closing = gt > j && bytes[gt - 1] == b'/';
        if !self_closing && xmp_name_allowed(name) {
            let content_start = gt + 1;
            if let Some(next_lt) = xml[content_start..].find('<') {
                let text = &xml[content_start..content_start + next_lt];
                let trimmed = text.trim();
                if !trimmed.is_empty() && !trimmed.contains('\n') {
                    push_xmp_field(&mut fields, name, trimmed);
                }
            }
        }
        // Continue inside the element so nested attributes/elements are still parsed.
        i = gt + 1;
    }
    fields
}

fn xmp_lookup<'a>(fields: &'a [(String, String)], suffixes: &[&str]) -> Option<&'a str> {
    for suffix in suffixes {
        for (name, value) in fields {
            if name.eq_ignore_ascii_case(suffix)
                || name
                    .rsplit(':')
                    .next()
                    .map(|local| local.eq_ignore_ascii_case(suffix.trim_start_matches("exif:").trim_start_matches("aux:").trim_start_matches("tiff:").trim_start_matches("exifEX:").trim_start_matches("photoshop:").trim_start_matches("xmp:")))
                    .unwrap_or(false)
            {
                return Some(value.as_str());
            }
        }
    }
    None
}

fn apply_xmp_fallbacks(summary: &mut ExifSummary, xmp: &[(String, String)]) {
    if summary.lens.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["aux:Lens", "exifEX:LensModel", "LensModel"]) {
            summary.lens = Some(clean_text(v, 120));
        }
    }
    if summary.model.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["tiff:Model"]) {
            summary.model = Some(clean_text(v, 120));
        }
    }
    if summary.make.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["tiff:Make"]) {
            summary.make = Some(clean_text(v, 80));
        }
    }
    if summary.date_taken.is_none() {
        if let Some(v) = xmp_lookup(
            xmp,
            &["photoshop:DateCreated", "xmp:CreateDate", "exif:DateTimeOriginal"],
        ) {
            summary.date_taken = Some(clean_text(v, 60));
        }
    }
    if summary.body_serial.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["aux:SerialNumber", "exifEX:BodySerialNumber"]) {
            summary.body_serial = Some(clean_text(v, 80));
        }
    }
    if summary.iso.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["exif:ISO"]) {
            let digits: String = v.chars().filter(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                summary.iso = Some(format!("ISO {digits}"));
            }
        }
    }
    if summary.aperture.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["exif:FNumber"]) {
            if let Ok(f) = v.trim().parse::<f64>() {
                summary.aperture = Some(format_aperture(f));
            }
        }
    }
    if summary.focal_length.is_none() {
        if let Some(v) = xmp_lookup(xmp, &["exif:FocalLength"]) {
            if let Ok(f) = v.trim().parse::<f64>() {
                summary.focal_length = Some(format_focal(f));
            }
        }
    }
}

fn apply_maker_note_fallbacks(summary: &mut ExifSummary, maker: &MakerNoteData) {
    if summary.lens.is_some() {
        return;
    }
    let all = maker.ascii_fields.iter().chain(maker.utf16_fields.iter());
    for s in all {
        let lower = s.to_ascii_lowercase();
        if (lower.contains("lens") || lower.contains("mm") || lower.contains("f/"))
            && s.len() >= 5
            && !lower.contains("http")
        {
            summary.lens = Some(s.clone());
            break;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Checksums
// ---------------------------------------------------------------------------------------------

fn compute_checksums(bytes: &[u8]) -> Checksums {
    let mut md5 = Md5::new();
    let mut sha = Sha256::new();
    for chunk in bytes.chunks(1024 * 1024) {
        md5.update(chunk);
        sha.update(chunk);
    }
    Checksums {
        md5: Some(hex_encode(&md5.finalize())),
        sha256: Some(hex_encode(&sha.finalize())),
        error: None,
    }
}

// ---------------------------------------------------------------------------------------------
// Main analysis entry point (runs on a background thread)
// ---------------------------------------------------------------------------------------------

fn build_live_info(live: Option<&LivePhoto>) -> LiveInfo {
    let Some(live) = live else {
        return LiveInfo {
            is_live: false,
            status: "Not a Live Photo — still image only".into(),
            source: "No paired video or embedded motion data".into(),
            ..Default::default()
        };
    };
    let duration = live.resolved_duration();
    let (status, source, marker, timestamp) = match &live.source {
        LiveSource::PairedVideo(_) => (
            "Paired — Live Photo ready".to_string(),
            format!("Folder pair · {}", live.video_name()),
            Some("Filename stem match".to_string()),
            None,
        ),
        LiveSource::MotionPhoto(info) => (
            format!("Embedded — {}", info.origin.label()),
            format!(
                "Appended MP4 ({}) inside JPEG, offset {}",
                info.brand, info.video_offset
            ),
            info.xmp_marker.clone().or_else(|| Some("ftyp box".into())),
            info.presentation_ts_us
                .map(|us| format!("Presentation timestamp {} s", trim_float(us as f64 / 1_000_000.0, 3))),
        ),
    };
    let _ = &live.source;
    LiveInfo {
        is_live: true,
        status,
        source,
        video_name: Some(live.video_name()),
        duration: duration.map(|d| format!("{d:.2} s")),
        timestamp,
        marker,
        video_size: live.video_size().map(format_bytes),
    }
}

/// Gather everything the inspector shows. This does file I/O, hashing and metadata parsing,
/// so call it from a worker thread.
pub fn analyze(
    path: &Path,
    meta: Option<&ImageMeta>,
    animation: Option<&AnimationInfo>,
    live: Option<&LivePhoto>,
) -> InspectorData {
    let mut data = InspectorData {
        file_name: path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("(unknown)")
            .to_string(),
        path: path.to_string_lossy().into_owned(),
        extension: path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_uppercase())
            .unwrap_or_else(|| "—".into()),
        format_label: crate::decoder::format_label(&crate::decoder::extension_lower(path)),
        ..Default::default()
    };
    data.live = build_live_info(live);
    data.animation = animation.cloned();

    if let Ok(md) = std::fs::metadata(path) {
        data.file_size = md.len();
        if let Ok(t) = md.modified() {
            data.modified = Some(format_system_time_utc(t));
        }
        if let Ok(t) = md.created() {
            data.created = Some(format_system_time_utc(t));
        }
    }
    if let Some(meta) = meta {
        data.width = Some(meta.width);
        data.height = Some(meta.height);
        data.bit_depth = Some(meta.bit_depth);
        data.color_model = Some(meta.color_model.clone());
        data.color_space = Some(meta.color_space.clone());
        data.icc_profile = meta.icc_profile.clone();
        data.decoder = Some(meta.format_label.clone());
        data.orientation = Some(meta.exif_orientation);
    }

    // Read the file once for XMP + checksums. (Metadata parsing below uses its own reader.)
    let file_bytes = std::fs::read(path);
    match &file_bytes {
        Ok(bytes) => {
            data.checksums = compute_checksums(bytes);
        }
        Err(e) => {
            data.checksums = Checksums {
                md5: None,
                sha256: None,
                error: Some(format!("Could not read file for checksums: {e}")),
            };
        }
    }

    // EXIF + MakerNotes
    let exif = crate::decoder::read_exif(path);
    match &exif {
        Some(exif) => {
            data.exif = build_exif_entries(exif);
            data.summary = build_exif_summary(exif);
            data.maker_note = extract_maker_note(exif);
            data.exif_status = format!("{} EXIF fields parsed", data.exif.len());
        }
        None => {
            data.exif_status = "No EXIF data found in this container.".into();
        }
    }

    // XMP
    if let Ok(bytes) = &file_bytes {
        if let Some(xml) = extract_xmp_text(bytes) {
            let fields = parse_xmp_fields(&xml);
            data.xmp = XmpData {
                present: true,
                packet_bytes: xml.len(),
                fields,
                raw: Some(xml),
            };
        }
    }
    if let Some(exif) = &exif {
        apply_xmp_fallbacks(&mut data.summary, &data.xmp.fields);
        apply_maker_note_fallbacks(&mut data.summary, &data.maker_note);
        let _ = exif;
    }

    // Helpful notes for missing pieces.
    if data.summary.make.is_none() && data.summary.model.is_none() {
        data.notes
            .push("No camera make/model was found in EXIF or XMP.".into());
    }
    if data.xmp.present && data.xmp.fields.is_empty() {
        data.notes
            .push("An XMP packet is present but has no simple key/value fields.".into());
    }
    data
}

// ---------------------------------------------------------------------------------------------
// Inspector sidebar UI
// ---------------------------------------------------------------------------------------------

fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.add_space(10.0);
    let response = egui::Frame::NONE
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(12)
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title.to_ascii_uppercase()).size(10.5).strong().color(ACCENT));
            ui.add_space(6.0);
            add(ui)
        });
    response.inner
}

fn kv_rows(ui: &mut egui::Ui, id: &str, rows: &[(&str, String)]) {
    if rows.is_empty() {
        return;
    }
    egui::Grid::new(id)
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            for (key, value) in rows {
                ui.label(RichText::new(*key).size(12.0).color(MUTED));
                ui.add(
                    egui::Label::new(RichText::new(value).size(12.5).color(TEXT))
                        .wrap()
                        .selectable(true),
                );
                ui.end_row();
            }
        });
}

fn empty_note(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.0).color(MUTED).italics());
}

fn copyable_hash(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(11.0).strong().color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .small_button("Copy")
                .on_hover_text(format!("Copy {label}"))
                .clicked()
            {
                ui.ctx().copy_text(value.to_string());
            }
        });
    });
    ui.add(
        egui::Label::new(
            RichText::new(value)
                .size(10.5)
                .monospace()
                .color(Color32::from_rgb(214, 220, 232)),
        )
        .wrap()
        .selectable(true),
    );
}

/// Inspector panels are dark; give standard widgets (collapse arrows, copy buttons, links, scroll
/// bars) readable colours in the current UI scope.
fn apply_dark_widgets(ui: &mut egui::Ui) {
    let v = ui.visuals_mut();
    v.dark_mode = true;
    v.override_text_color = Some(TEXT);
    v.extreme_bg_color = Color32::from_rgb(12, 13, 16);
    v.panel_fill = PANEL_BG;
    v.selection.bg_fill = Color32::from_rgb(30, 74, 112);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.hyperlink_color = ACCENT;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, CARD_BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(214, 218, 228));
    v.widgets.inactive.bg_fill = CARD_BG;
    v.widgets.inactive.weak_bg_fill = CARD_BG;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, CARD_BORDER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.bg_fill = CARD_BORDER;
    v.widgets.hovered.weak_bg_fill = CARD_BORDER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(86, 92, 110));
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.bg_fill = Color32::from_rgb(40, 82, 120);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(40, 82, 120);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.open.bg_fill = CARD_BG;
    v.widgets.open.weak_bg_fill = CARD_BG;
}

/// Draw the full inspector sidebar. `data == None` shows a loading or error state.
pub fn show_inspector(
    ui: &mut egui::Ui,
    data: Option<&InspectorData>,
    loading: bool,
    error: Option<&str>,
) {
    apply_dark_widgets(ui);
    ui.painter().rect_filled(ui.max_rect(), 0.0, PANEL_BG);
    egui::Frame::NONE
        .fill(PANEL_BG)
        .inner_margin(egui::Margin::symmetric(14, 10))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    let Some(d) = data else {
                        ui.add_space(28.0);
                        ui.vertical_centered(|ui| {
                            if loading {
                                ui.add(egui::Spinner::new().size(26.0).color(ACCENT));
                                ui.add_space(10.0);
                                ui.label(RichText::new("Inspecting file…").size(14.0).color(TEXT));
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("EXIF · XMP · MakerNotes · colour · checksums")
                                        .size(11.5)
                                        .color(MUTED),
                                );
                            } else {
                                ui.label(RichText::new("Inspector unavailable").size(14.0).color(TEXT));
                                if let Some(err) = error {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(err).size(12.0).color(MUTED));
                                }
                            }
                        });
                        return;
                    };

                    // Header
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&d.format_label).size(11.0).strong().color(ACCENT));
                        if let Some(ext) = Some(d.extension.as_str()) {
                            ui.label(RichText::new(format!("· {ext}")).size(11.0).color(MUTED));
                        }
                        if d.live.is_live {
                            ui.label(
                                RichText::new("● LIVE")
                                    .size(11.0)
                                    .strong()
                                    .color(LIVE_RED),
                            );
                        }
                    });
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(RichText::new(&d.file_name).size(17.0).strong().color(TEXT))
                            .wrap(),
                    );
                    if let Some(exif) = d
                        .summary
                        .model
                        .as_ref()
                        .or(d.summary.make.as_ref())
                    {
                        ui.label(RichText::new(exif).size(12.0).color(MUTED));
                    }
                    ui.add(
                        egui::Label::new(RichText::new(&d.path).size(10.5).color(MUTED)).wrap(),
                    );

                    // Quick chips
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        if let (Some(w), Some(h)) = (d.width, d.height) {
                            chip(ui, &format!("{w} × {h}"));
                            let mp = (w as f64 * h as f64) / 1_000_000.0;
                            if mp >= 0.8 {
                                chip(ui, &format!("{mp:.1} MP"));
                            }
                        }
                        if d.file_size > 0 {
                            chip(ui, &format_bytes(d.file_size));
                        }
                        if let Some(bits) = d.bit_depth {
                            chip(ui, &format!("{bits}-bit"));
                        }
                    });

                    // Capture / EXIF summary
                    let s = &d.summary;
                    let mut capture: Vec<(&str, String)> = Vec::new();
                    if s.make.is_some() || s.model.is_some() {
                        let device = [s.make.clone(), s.model.clone()]
                            .into_iter()
                            .flatten()
                            .collect::<Vec<_>>()
                            .join(" ");
                        let device = if s.make.as_deref() == Some(s.model.as_deref().unwrap_or("")) {
                            s.model.clone().unwrap_or(device)
                        } else {
                            device
                        };
                        capture.push(("Device", device));
                    }
                    if let Some(v) = &s.lens {
                        capture.push(("Lens", v.clone()));
                    }
                    if let Some(v) = &s.focal_length {
                        let text = match &s.focal_length_35mm {
                            Some(eq) if *eq != *v => format!("{v}  ({eq} equiv.)"),
                            _ => v.clone(),
                        };
                        capture.push(("Focal length", text));
                    }
                    if let Some(v) = &s.aperture {
                        capture.push(("Aperture", v.clone()));
                    }
                    if let Some(v) = &s.shutter {
                        capture.push(("Shutter", v.clone()));
                    }
                    if let Some(v) = &s.iso {
                        capture.push(("ISO", v.clone()));
                    }
                    if let Some(v) = &s.exposure_bias {
                        capture.push(("Exposure bias", v.clone()));
                    }
                    if let Some(v) = &s.flash {
                        capture.push(("Flash", v.clone()));
                    }
                    if let Some(v) = &s.date_taken {
                        capture.push(("Captured", v.clone()));
                    }
                    if let Some(v) = &s.white_balance {
                        capture.push(("White balance", v.clone()));
                    }
                    if let Some(v) = &s.exposure_program {
                        capture.push(("Exposure program", v.clone()));
                    }
                    if let Some(v) = &s.metering_mode {
                        capture.push(("Metering", v.clone()));
                    }
                    if let Some(v) = &s.body_serial {
                        capture.push(("Body serial", v.clone()));
                    }
                    if let Some(v) = &s.lens_serial {
                        capture.push(("Lens serial", v.clone()));
                    }
                    if let Some(v) = &s.artist {
                        capture.push(("Artist", v.clone()));
                    }
                    if let Some(v) = &s.copyright {
                        capture.push(("Copyright", v.clone()));
                    }
                    if let Some(v) = &s.software {
                        capture.push(("Software", v.clone()));
                    }

                    card(ui, "Capture", |ui| {
                        if capture.is_empty() {
                            empty_note(ui, "No camera or exposure EXIF fields were found.");
                        } else {
                            let rows: Vec<(&str, String)> = capture;
                            kv_rows(ui, "capture_grid", &rows);
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.label(RichText::new("LOCATION").size(10.0).strong().color(MUTED));
                        ui.add_space(4.0);
                        if let Some(link) = &s.gps_link {
                            if let Some(text) = &s.gps_text {
                                ui.add(
                                    egui::Label::new(RichText::new(text).size(12.0).color(TEXT))
                                        .wrap()
                                        .selectable(true),
                                );
                            }
                            if let Some(alt) = &s.gps_altitude {
                                ui.label(RichText::new(format!("Altitude {alt}")).size(11.5).color(MUTED));
                            }
                            ui.add_space(3.0);
                            ui.hyperlink_to(
                                RichText::new("Open in OpenStreetMap ↗").size(12.0).color(ACCENT),
                                link,
                            );
                        } else {
                            empty_note(ui, "No GPS coordinates recorded.");
                        }
                    });

                    // Colour space / bit depth / decoder
                    let mut pixel_rows: Vec<(&str, String)> = Vec::new();
                    if let Some(v) = &d.color_space {
                        pixel_rows.push(("Color space", v.clone()));
                    }
                    if let Some(v) = &d.bit_depth {
                        let model = d.color_model.clone().unwrap_or_default();
                        let text = if model.is_empty() {
                            format!("{v}-bit per channel")
                        } else {
                            format!("{v}-bit per channel · {model}")
                        };
                        pixel_rows.push(("Bit depth", text));
                    }
                    if let Some(v) = &d.icc_profile {
                        pixel_rows.push(("ICC profile", v.clone()));
                    }
                    if let Some(v) = &d.decoder {
                        pixel_rows.push(("Decoded by", v.clone()));
                    }
                    if let Some(ori) = d.orientation {
                        if ori > 1 {
                            pixel_rows.push(("EXIF orientation", format!("{ori} (auto-corrected)")));
                        } else {
                            pixel_rows.push(("EXIF orientation", "1 (normal)".into()));
                        }
                    }
                    if let (Some(w), Some(h)) = (d.width, d.height) {
                        pixel_rows.push(("Pixel size", format!("{w} × {h}")));
                    }
                    card(ui, "Color & Pixels", |ui| {
                        if pixel_rows.is_empty() {
                            empty_note(ui, "Pixel details are not available yet.");
                        } else {
                            kv_rows(ui, "pixel_grid", &pixel_rows);
                        }
                    });

                    // Live Photo status
                    let live = &d.live;
                    card(ui, "Live Photo", |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let color = if live.is_live { GOOD } else { MUTED };
                            ui.label(RichText::new("●").size(12.0).color(color));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&live.status).size(12.5).strong().color(TEXT),
                                )
                                .wrap(),
                            );
                        });
                        ui.add_space(4.0);
                        let mut rows: Vec<(&str, String)> = vec![("Source", live.source.clone())];
                        if let Some(v) = &live.video_name {
                            rows.push(("Video", v.clone()));
                        }
                        if let Some(v) = &live.duration {
                            rows.push(("Duration", v.clone()));
                        } else if live.is_live {
                            rows.push(("Duration", "Duration not available".into()));
                        }
                        if let Some(v) = &live.video_size {
                            rows.push(("Video size", v.clone()));
                        }
                        if let Some(v) = &live.marker {
                            rows.push(("Detected by", v.clone()));
                        }
                        if let Some(v) = &live.timestamp {
                            rows.push(("Timestamp", v.clone()));
                        }
                        kv_rows(ui, "live_grid", &rows);
                    });

                    // Animation details (GIF / APNG / WebP)
                    if let Some(anim) = &d.animation {
                        card(ui, "Animation", |ui| {
                            let rows: Vec<(&str, String)> = vec![
                                ("Format", anim.format.clone()),
                                ("Frames", anim.frame_count.to_string()),
                                ("Average FPS", format!("{:.2}", anim.avg_fps)),
                                (
                                    "Total duration",
                                    format!("{:.2} s ({} ms)", anim.total_ms as f64 / 1000.0, anim.total_ms),
                                ),
                                ("Loop", anim.loop_label.clone()),
                            ];
                            kv_rows(ui, "anim_grid", &rows);
                            if !anim.frames.is_empty() {
                                ui.add_space(6.0);
                                egui::CollapsingHeader::new(
                                    RichText::new(format!(
                                        "Per-frame delays & disposal ({} frames)",
                                        anim.frames.len()
                                    ))
                                    .size(12.0)
                                    .color(ACCENT),
                                )
                                .id_salt("anim_frames")
                                .default_open(false)
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("anim_frames_scroll")
                                        .max_height(220.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            egui::Grid::new("anim_frames_grid")
                                                .num_columns(3)
                                                .spacing([10.0, 3.0])
                                                .show(ui, |ui| {
                                                    ui.label(RichText::new("#").size(10.5).strong().color(MUTED));
                                                    ui.label(RichText::new("Delay").size(10.5).strong().color(MUTED));
                                                    ui.label(RichText::new("Disposal").size(10.5).strong().color(MUTED));
                                                    ui.end_row();
                                                    for f in &anim.frames {
                                                        ui.label(RichText::new(f.index.to_string()).size(11.0).color(TEXT));
                                                        ui.label(RichText::new(format!("{} ms", f.delay_ms)).size(11.0).color(TEXT));
                                                        ui.label(RichText::new(&f.disposal).size(11.0).color(MUTED));
                                                        ui.end_row();
                                                    }
                                                });
                                        });
                                });
                            }
                        });
                    }

                    // Checksums
                    card(ui, "Checksums", |ui| {
                        if let Some(err) = &d.checksums.error {
                            empty_note(ui, err);
                        }
                        if let Some(md5) = &d.checksums.md5 {
                            copyable_hash(ui, "MD5", md5);
                        }
                        if d.checksums.md5.is_some() && d.checksums.sha256.is_some() {
                            ui.add_space(8.0);
                        }
                        if let Some(sha) = &d.checksums.sha256 {
                            copyable_hash(ui, "SHA-256", sha);
                        }
                        if d.checksums.md5.is_none() && d.checksums.sha256.is_none() && d.checksums.error.is_none() {
                            ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                        }
                    });

                    // Full EXIF
                    card(ui, "EXIF", |ui| {
                        ui.label(RichText::new(&d.exif_status).size(11.0).color(MUTED));
                        if !d.exif.is_empty() {
                            ui.add_space(4.0);
                            egui::CollapsingHeader::new(
                                RichText::new(format!("All EXIF tags ({})", d.exif.len()))
                                    .size(12.0)
                                    .color(ACCENT),
                            )
                            .id_salt("exif_all")
                            .default_open(true)
                            .show(ui, |ui| {
                                for entry in &d.exif {
                                    ui.add_space(5.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(
                                            RichText::new(&entry.tag)
                                                .size(11.5)
                                                .strong()
                                                .color(TEXT),
                                        );
                                        ui.label(
                                            RichText::new(format!("· {}", entry.group))
                                                .size(10.5)
                                                .color(MUTED),
                                        );
                                    });
                                    if !entry.description.is_empty() {
                                        ui.label(
                                            RichText::new(&entry.description).size(10.5).color(MUTED),
                                        );
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&entry.value)
                                                .size(11.5)
                                                .color(Color32::from_rgb(214, 220, 232)),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                }
                            });
                        }
                    });

                    // XMP
                    card(ui, "XMP", |ui| {
                        if !d.xmp.present {
                            empty_note(ui, "No XMP packet found in this file.");
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "Packet · {} bytes · {} fields",
                                    d.xmp.packet_bytes,
                                    d.xmp.fields.len()
                                ))
                                .size(11.0)
                                .color(MUTED),
                            );
                            if d.xmp.fields.is_empty() {
                                empty_note(ui, "No simple key/value fields in the XMP packet.");
                            } else {
                                ui.add_space(4.0);
                                egui::Grid::new("xmp_fields_grid")
                                    .num_columns(2)
                                    .spacing([10.0, 5.0])
                                    .show(ui, |ui| {
                                        for (name, value) in &d.xmp.fields {
                                            ui.label(RichText::new(name).size(11.0).color(MUTED));
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(value).size(11.5).color(TEXT),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                            ui.end_row();
                                        }
                                    });
                            }
                            if let Some(raw) = &d.xmp.raw {
                                ui.add_space(6.0);
                                egui::CollapsingHeader::new(
                                    RichText::new("Raw XMP packet").size(12.0).color(ACCENT),
                                )
                                .id_salt("xmp_raw")
                                .default_open(false)
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        if ui.small_button("Copy XML").clicked() {
                                            ui.ctx().copy_text(raw.clone());
                                        }
                                    });
                                    egui::ScrollArea::both()
                                        .id_salt("xmp_raw_scroll")
                                        .max_height(220.0)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(raw)
                                                        .size(10.0)
                                                        .monospace()
                                                        .color(Color32::from_rgb(200, 208, 222)),
                                                )
                                                .selectable(true),
                                            );
                                        });
                                });
                            }
                        }
                    });

                    // MakerNotes
                    card(ui, "MakerNotes", |ui| {
                        let m = &d.maker_note;
                        if !m.present {
                            empty_note(ui, "No MakerNote block in the EXIF data.");
                        } else {
                            ui.label(
                                RichText::new(format!(
                                    "Vendor block · {} bytes · {} printable strings",
                                    m.byte_len,
                                    m.ascii_fields.len() + m.utf16_fields.len()
                                ))
                                .size(11.0)
                                .color(MUTED),
                            );
                            if m.ascii_fields.is_empty() && m.utf16_fields.is_empty() {
                                empty_note(ui, "No printable fields were found in the block.");
                            } else {
                                ui.add_space(4.0);
                                for s in m.ascii_fields.iter().chain(m.utf16_fields.iter()) {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("·").size(12.0).color(ACCENT));
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(s).size(11.5).color(TEXT),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    });
                                }
                            }
                            ui.add_space(6.0);
                            egui::CollapsingHeader::new(
                                RichText::new(format!("Raw bytes ({} bytes)", m.byte_len))
                                    .size(12.0)
                                    .color(ACCENT),
                            )
                            .id_salt("makernote_raw")
                            .default_open(false)
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    if ui.small_button("Copy full hex").clicked() {
                                        ui.ctx().copy_text(hex_dump(&m.raw_bytes));
                                    }
                                });
                                egui::ScrollArea::both()
                                    .id_salt("makernote_raw_scroll")
                                    .max_height(220.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&m.hex_preview)
                                                    .size(10.0)
                                                    .monospace()
                                                    .color(Color32::from_rgb(200, 208, 222)),
                                            )
                                            .selectable(true),
                                        );
                                    });
                            });
                        }
                    });

                    // File info
                    let mut file_rows: Vec<(&str, String)> = vec![
                        ("File name", d.file_name.clone()),
                        ("Format", d.format_label.clone()),
                        ("Size", format!("{} ({})", format_bytes(d.file_size), d.file_size)),
                    ];
                    if let Some(v) = &d.modified {
                        file_rows.push(("Modified", v.clone()));
                    }
                    if let Some(v) = &d.created {
                        file_rows.push(("Created", v.clone()));
                    }
                    file_rows.push(("Path", d.path.clone()));
                    card(ui, "File", |ui| {
                        kv_rows(ui, "file_grid", &file_rows);
                    });

                    if !d.notes.is_empty() {
                        ui.add_space(10.0);
                        for note in &d.notes {
                            ui.label(RichText::new(format!("Note: {note}")).size(11.0).color(MUTED));
                        }
                    }
                    ui.add_space(16.0);
                });
        });
}

fn chip(ui: &mut egui::Ui, text: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgb(35, 37, 46))
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .corner_radius(255)
        .inner_margin(egui::Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(TEXT));
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_and_dates() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.50 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.00 MB");
        // 2024-02-29 12:34:56 UTC
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_709_210_096);
        assert_eq!(format_system_time_utc(t), "2024-02-29 12:34:56 UTC");
    }

    #[test]
    fn parses_xmp_attributes_and_elements() {
        let xml = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="Lumina">
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:aux="http://ns.adobe.com/exif/1.0/aux/" xmlns:tiff="http://ns.adobe.com/tiff/1.0/" aux:Lens="RF 24-70mm F2.8L" tiff:Model="Canon EOS R5" exif:ISO="400" xmlns:exif="http://ns.adobe.com/exif/1.0/">
<photoshop:DateCreated>2025-05-01T10:20:30</photoshop:DateCreated>
</rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let fields = parse_xmp_fields(xml);
        let get = |n: &str| fields.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        assert_eq!(get("aux:Lens"), Some("RF 24-70mm F2.8L"));
        assert_eq!(get("tiff:Model"), Some("Canon EOS R5"));
        assert_eq!(get("exif:ISO"), Some("400"));
        assert_eq!(get("photoshop:DateCreated"), Some("2025-05-01T10:20:30"));
        assert!(!fields.iter().any(|(k, _)| k.starts_with("xmlns")));
    }

    #[test]
    fn extracts_printable_maker_note_strings() {
        let mut raw = Vec::new();
        raw.extend_from_slice(b"\x01\x02\x03RF24-70mm F2.8 L IS USM\x00\x04\x05");
        raw.extend_from_slice(&[0xFF, 0x00, 0xFE, 0x00]);
        raw.extend_from_slice(b"Canon EOS R5");
        let mut fake_exif_fields: Vec<String> = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        for &b in &raw {
            if (0x20..=0x7e).contains(&b) {
                current.push(b);
            } else {
                push_ascii_candidate(&mut current, &mut fake_exif_fields);
            }
        }
        push_ascii_candidate(&mut current, &mut fake_exif_fields);
        assert!(fake_exif_fields.iter().any(|s| s == "RF24-70mm F2.8 L IS USM"));
        assert!(fake_exif_fields.iter().any(|s| s == "Canon EOS R5"));
    }

    #[test]
    fn helper_formatters() {
        assert_eq!(format_shutter(0.004), "1/250 s");
        assert_eq!(format_shutter(2.0), "2 s");
        assert_eq!(format_aperture(2.79999), "f/2.8");
        assert_eq!(format_focal(50.0), "50 mm");
    }
}
