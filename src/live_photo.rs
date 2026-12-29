//! Apple Live Photos and Android Motion Photos.
//!
//! * Folder pairing matches `IMG_001.HEIC` / `IMG_001.JPG` with `IMG_001.MOV` (or `.MP4`)
//!   by filename stem so the paired video never appears as a duplicate tile.
//! * Embedded Motion Photos (Google Camera `MicroVideo` / Container directory, Samsung
//!   `MotionPhoto`, or any JPEG with a trailing MP4 `ftyp` box) are detected and their video
//!   bytes are extracted into memory (and later a temporary file for FFmpeg).
//! * Playback streams RGBA frames from an `ffmpeg-sidecar` stdout pipe and plays the
//!   extracted soundtrack through `rodio` (WASAPI on Windows), with a smooth cross-fade
//!   back to the high resolution still when the user releases the LIVE badge.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ffmpeg_sidecar::child::FfmpegChild;
use ffmpeg_sidecar::command::FfmpegCommand;
use ffmpeg_sidecar::ffprobe::ffprobe_path;
#[cfg(windows)]
use ffmpeg_sidecar::paths::ffmpeg_path;
#[cfg(windows)]
use std::sync::mpsc::RecvTimeoutError;

use crate::decoder::{extension_lower, is_raw_extension, is_supported_image, wait_for_ffmpeg};

pub const VIDEO_EXTENSIONS: &[&str] = &["mov", "mp4", "m4v"];

// ---------------------------------------------------------------------------------------------
// Folder pairing
// ---------------------------------------------------------------------------------------------

fn video_priority(ext: &str) -> u8 {
    match ext {
        "mov" => 0,
        "mp4" => 1,
        "m4v" => 2,
        _ => 9,
    }
}

fn still_priority(ext: &str) -> u8 {
    match ext {
        "heic" | "heif" | "hif" => 0,
        "dng" => 1,
        _ if is_raw_extension(ext) => 2,
        "jpg" | "jpeg" | "jpe" | "jfif" => 3,
        "png" | "apng" => 4,
        "avif" | "jxl" => 5,
        _ => 6,
    }
}

fn stem_key(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default()
}

/// Pair still images with videos that share the same filename stem (case-insensitive).
///
/// Returns a map `still -> video`. Only the best still per stem is paired (HEIC/HEIF first,
/// then RAW, then JPEG, ...) and .MOV is preferred over .MP4. Videos without a still are not
/// returned, so they can be ignored by the gallery.
pub fn pair_folder(still_paths: &[PathBuf], video_paths: &[PathBuf]) -> HashMap<PathBuf, PathBuf> {
    let mut stills: HashMap<String, PathBuf> = HashMap::new();
    for path in still_paths {
        let ext = extension_lower(path);
        if !is_supported_image(path) {
            continue;
        }
        let key = stem_key(path);
        if key.is_empty() {
            continue;
        }
        let replace = match stills.get(&key) {
            None => true,
            Some(existing) => {
                let new_rank = (still_priority(&ext), path.as_os_str());
                let old_rank = (still_priority(&extension_lower(existing)), existing.as_os_str());
                new_rank < old_rank
            }
        };
        if replace {
            stills.insert(key, path.clone());
        }
    }

    let mut videos: HashMap<String, PathBuf> = HashMap::new();
    for path in video_paths {
        let ext = extension_lower(path);
        if !VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let key = stem_key(path);
        if key.is_empty() {
            continue;
        }
        let replace = match videos.get(&key) {
            None => true,
            Some(existing) => {
                let new_rank = (video_priority(&ext), path.as_os_str());
                let old_rank = (video_priority(&extension_lower(existing)), existing.as_os_str());
                new_rank < old_rank
            }
        };
        if replace {
            videos.insert(key, path.clone());
        }
    }

    let mut pairs = HashMap::new();
    for (stem, video) in videos {
        if let Some(still) = stills.get(&stem) {
            pairs.insert(still.clone(), video);
        }
    }
    pairs
}

/// Human readable name of a paired video extension, e.g. "MOV".
pub fn video_kind_label(path: &Path) -> String {
    let ext = extension_lower(path);
    if ext.is_empty() {
        "Video".into()
    } else {
        ext.to_ascii_uppercase()
    }
}

// ---------------------------------------------------------------------------------------------
// Live Photo data model
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionOrigin {
    Google,
    Samsung,
    Generic,
}

impl MotionOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Google => "Google Motion Photo",
            Self::Samsung => "Samsung Motion Photo",
            Self::Generic => "Embedded Motion Photo",
        }
    }
}

/// Extracted embedded video bytes and their metadata.
#[derive(Debug, Clone)]
pub struct MotionPhotoInfo {
    pub bytes: Arc<[u8]>,
    pub origin: MotionOrigin,
    /// MP4 major brand, e.g. `mp42` or `isom`.
    pub brand: String,
    /// Offset of the video inside the original JPEG (informational).
    pub video_offset: usize,
    pub duration_secs: Option<f64>,
    pub presentation_ts_us: Option<i64>,
    /// Short hint of the XMP marker that identified this file.
    pub xmp_marker: Option<String>,
}

#[derive(Debug, Clone)]
pub enum LiveSource {
    /// A `.MOV` / `.MP4` / `.M4V` beside the still with the same filename stem.
    PairedVideo(PathBuf),
    /// Video bytes appended to a JPEG (Google / Samsung Motion Photo).
    MotionPhoto(MotionPhotoInfo),
}

/// A Live Photo attached to a gallery item.
#[derive(Debug, Clone)]
pub struct LivePhoto {
    pub source: LiveSource,
    pub duration_secs: Option<f64>,
}

impl LivePhoto {
    pub fn paired_video(path: PathBuf) -> Self {
        Self {
            source: LiveSource::PairedVideo(path),
            duration_secs: None,
        }
    }

    pub fn from_embedded(info: MotionPhotoInfo) -> Self {
        let duration = info.duration_secs;
        Self {
            source: LiveSource::MotionPhoto(info),
            duration_secs: duration,
        }
    }

    /// Short label used in badges and the inspector, e.g. "LIVE · MOV" or "LIVE · Motion Photo".
    pub fn short_label(&self) -> String {
        match &self.source {
            LiveSource::PairedVideo(video) => {
                format!("LIVE · {}", video_kind_label(video))
            }
            LiveSource::MotionPhoto(info) => format!("LIVE · {}", info.origin.label()),
        }
    }

    /// Name of the source video (paired file name or embedded MP4).
    pub fn video_name(&self) -> String {
        match &self.source {
            LiveSource::PairedVideo(video) => video
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video")
                .to_string(),
            LiveSource::MotionPhoto(info) => format!("embedded {}.mp4", info.brand),
        }
    }

    /// Resolve the duration, probing paired videos with ffprobe (or an in-file `mvhd` scan).
    pub fn resolved_duration(&self) -> Option<f64> {
        if let Some(d) = self.duration_secs {
            return Some(d);
        }
        match &self.source {
            LiveSource::PairedVideo(video) => probe_video_duration(video),
            LiveSource::MotionPhoto(info) => info
                .duration_secs
                .or_else(|| parse_mp4_duration(&info.bytes)),
        }
    }

    /// Total video size in bytes where cheaply known.
    pub fn video_size(&self) -> Option<u64> {
        match &self.source {
            LiveSource::PairedVideo(video) => std::fs::metadata(video).ok().map(|m| m.len()),
            LiveSource::MotionPhoto(info) => Some(info.bytes.len() as u64),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Embedded Motion Photo detection
// ---------------------------------------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0usize;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        // memchr-style skip to the first byte
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = haystack.len() - needle.len();
    loop {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

/// Extract the XMP packet from a JPEG (or any file containing an XMP wrapper).
fn extract_xmp_packet(bytes: &[u8]) -> Option<String> {
    let start_markers: [&[u8]; 2] = [b"<x:xmpmeta", b"<rdf:RDF"];
    let end_markers: [&[u8]; 2] = [b"</x:xmpmeta>", b"</rdf:RDF>"];
    for (start_marker, end_marker) in start_markers.iter().zip(end_markers.iter()) {
        if let Some(start) = find_subslice(bytes, start_marker) {
            if let Some(rel_end) = find_subslice(&bytes[start..], end_marker) {
                let end = start + rel_end + end_marker.len();
                return Some(String::from_utf8_lossy(&bytes[start..end]).into_owned());
            }
        }
    }
    // Some cameras place raw XMP attributes in a packet we can still mine: search the
    // first 512 KiB for the most common marker and cut a generous window.
    let head = &bytes[..bytes.len().min(512 * 1024)];
    for marker in [b"GCamera:MicroVideo".as_slice(), b"MotionPhoto".as_slice()] {
        if let Some(pos) = find_subslice(head, marker) {
            let start = pos.saturating_sub(256);
            let end = (pos + 4096).min(head.len());
            return Some(String::from_utf8_lossy(&head[start..end]).into_owned());
        }
    }
    None
}

/// Find `name="value"` (XML attribute, optionally namespace-prefixed) in a fragment.
fn attr_value<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let bytes = xml.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(name) {
        let idx = from + rel;
        let prev_ok = idx == 0
            || matches!(
                bytes[idx - 1],
                b':' | b' ' | b'\t' | b'\n' | b'\r' | b'<'
            );
        let mut j = idx + name.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if prev_ok && j < bytes.len() && bytes[j] == b'=' {
            j += 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                let quote = bytes[j] as char;
                let start = j + 1;
                if let Some(end_rel) = xml[start..].find(quote) {
                    return Some(&xml[start..start + end_rel]);
                }
            }
        }
        from = idx + name.len().max(1);
    }
    None
}

/// Find `<prefix:name>value</prefix:name>` or `<name>value</name>` in a fragment.
fn element_value<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let close_needle = format!(":{name}>");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&close_needle) {
        let idx = from + rel;
        // Walk back to the opening '<'.
        let open = xml[..idx].rfind('<')?;
        let after_open = idx + close_needle.len();
        if let Some(end_rel) = xml[after_open..].find('<') {
            let value = xml[after_open..after_open + end_rel].trim();
            if !value.is_empty() {
                return Some(value);
            }
        }
        from = idx + close_needle.len();
        let _ = open;
    }
    None
}

/// Return an integer / timestamp value from either an XMP attribute or element.
fn xmp_number(xml: &str, name: &str) -> Option<i64> {
    attr_value(xml, name)
        .or_else(|| element_value(xml, name))
        .and_then(|v| v.trim().parse::<i64>().ok())
}

/// Length of the `MotionPhoto` video item from a Google/Adobe `Container:Directory`.
fn container_video_length(xml: &str) -> Option<u64> {
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find("video/mp4") {
        let pos = from + rel;
        let window_end = (pos + 800).min(xml.len());
        let window = &xml[pos..window_end];
        if let Some(len) = attr_value(window, "Length")
            .or_else(|| element_value(window, "Length"))
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            return Some(len);
        }
        from = pos + "video/mp4".len();
    }
    None
}

fn last_jpeg_eoi_before(data: &[u8], before: usize) -> Option<usize> {
    let limit = before.min(data.len());
    let mut i = limit;
    while i >= 2 {
        if data[i - 2] == 0xFF && data[i - 1] == 0xD9 {
            return Some(i);
        }
        i -= 1;
    }
    None
}

/// Validate a chain of ISO BMFF boxes starting at `start`; returns the major brand if valid.
fn validate_mp4_chain(data: &[u8], start: usize) -> Option<String> {
    let mut pos = start;
    let mut boxes = 0usize;
    let mut brand: Option<String> = None;
    let mut saw_media = false;
    let mut saw_ftyp = false;
    while pos + 8 <= data.len() && boxes < 256 {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as u64;
        let kind = &data[pos + 4..pos + 8];
        if !kind.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            break;
        }
        let size = if size32 == 1 {
            if pos + 16 > data.len() {
                return None;
            }
            u64::from_be_bytes(data[pos + 8..pos + 16].try_into().ok()?)
        } else if size32 == 0 {
            (data.len() - pos) as u64
        } else {
            size32
        };
        let header = if size32 == 1 { 16 } else { 8 };
        if size < header as u64 {
            if boxes == 0 {
                return None;
            }
            break;
        }
        let end = pos.saturating_add(size as usize);
        if end > data.len() {
            if boxes == 0 {
                return None;
            }
            // A final truncated box (unusual) is tolerated once media boxes were seen.
            break;
        }
        if boxes == 0 {
            if kind != b"ftyp" || size < 16 {
                return None;
            }
            let brand_bytes = &data[pos + 8..pos + 12];
            let brand_text = String::from_utf8_lossy(brand_bytes).trim().to_string();
            if !matches!(
                brand_text.as_str(),
                "mp42" | "mp41" | "isom" | "iso2" | "iso4" | "iso5" | "iso6" | "avc1" | "M4V "
                    | "qt  " | "MSNV" | "3gp4" | "3gp5" | "3g2a" | "mmp4" | "f4v "
            ) {
                return None;
            }
            saw_ftyp = true;
            brand = Some(brand_text);
        } else if matches!(kind, b"moov" | b"mdat" | b"moof" | b"wide" | b"free" | b"skip") {
            if kind == b"moov" || kind == b"mdat" {
                saw_media = true;
            }
        } else {
            // Unknown top-level box: still structurally valid, keep scanning.
        }
        pos = end;
        boxes += 1;
        if size32 == 0 {
            break;
        }
    }
    if !saw_ftyp || boxes == 0 {
        return None;
    }
    // Either we saw media boxes, or the file consists of a valid ftyp box plus following data.
    if !saw_media && pos < data.len() && (data.len() - pos) > 64 * 1024 {
        // A large amount of trailing data that is not valid BMFF is suspicious.
        return None;
    }
    brand
}

/// Find a trailing MP4 (`ftyp` box) appended after the JPEG EOI marker.
fn find_trailing_mp4(data: &[u8]) -> Option<(usize, String)> {
    let mut search_end = data.len();
    let mut attempts = 0usize;
    while attempts < 32 && search_end > 16 {
        let Some(pos) = rfind_subslice(&data[..search_end], b"ftyp") else {
            break;
        };
        attempts += 1;
        if pos >= 4 {
            let start = pos - 4;
            if let Some(eoi) = last_jpeg_eoi_before(data, start) {
                if start >= eoi {
                    if let Some(brand) = validate_mp4_chain(data, start) {
                        return Some((start, brand));
                    }
                }
            }
        }
        search_end = pos;
    }
    None
}

fn looks_like_mp4_start(data: &[u8], offset: usize) -> Option<(usize, String)> {
    if offset >= data.len() {
        return None;
    }
    // The computed start may include a little padding; search a small window for a valid ftyp.
    let lo = offset.saturating_sub(8);
    let hi = (offset + 64).min(data.len().saturating_sub(4));
    if lo >= hi {
        return None;
    }
    let window = &data[lo..hi];
    let mut from = 0usize;
    while let Some(rel) = find_subslice(&window[from..], b"ftyp") {
        let pos = lo + from + rel;
        if pos >= 4 {
            let start = pos - 4;
            if let Some(brand) = validate_mp4_chain(data, start) {
                return Some((start, brand));
            }
        }
        from = from + rel + 1;
    }
    None
}

/// Parse the duration from an MP4 `moov/mvhd` box.
pub fn parse_mp4_duration(data: &[u8]) -> Option<f64> {
    // Fast path: scan for `mvhd` and decode its timescale/duration fields.
    let mut from = 0usize;
    let mut tries = 0usize;
    while tries < 32 {
        let rel = find_subslice(&data[from..], b"mvhd")?;
        let pos = from + rel;
        tries += 1;
        let payload = pos + 4;
        if payload + 20 <= data.len() {
            let version = data[payload];
            let (timescale, duration) = if version == 1 && payload + 32 <= data.len() {
                (
                    u32::from_be_bytes(data[payload + 20..payload + 24].try_into().ok()?) as u64,
                    u64::from_be_bytes(data[payload + 24..payload + 32].try_into().ok()?),
                )
            } else {
                (
                    u32::from_be_bytes(data[payload + 12..payload + 16].try_into().ok()?) as u64,
                    u32::from_be_bytes(data[payload + 16..payload + 20].try_into().ok()?) as u64,
                )
            };
            if timescale > 0 && duration > 0 && duration != u32::MAX as u64 {
                return Some(duration as f64 / timescale as f64);
            }
        }
        from = pos + 4;
    }
    None
}

/// Detect a Google/Samsung Motion Photo from raw file bytes.
pub fn detect_motion_photo_bytes(data: &[u8]) -> Option<MotionPhotoInfo> {
    // Must be a JPEG.
    if data.len() < 4096 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let xmp = extract_xmp_packet(data).unwrap_or_default();
    let microvideo = attr_value(&xmp, "MicroVideo")
        .or_else(|| element_value(&xmp, "MicroVideo"))
        .map(|s| s.to_string());
    let motion_photo = attr_value(&xmp, "MotionPhoto")
        .or_else(|| element_value(&xmp, "MotionPhoto"))
        .map(|s| s.to_string());
    let microvideo_offset = xmp_number(&xmp, "MicroVideoOffset");
    let container_len = container_video_length(&xmp);
    let timestamp_us = xmp_number(&xmp, "MicroVideoPresentationTimestampUs")
        .or_else(|| xmp_number(&xmp, "MotionPhotoPresentationTimestampUs"));
    let has_xmp_marker = microvideo.is_some()
        || motion_photo.is_some()
        || microvideo_offset.is_some()
        || container_len.is_some()
        || xmp.contains("MotionPhoto")
        || xmp.contains("MicroVideo")
        || xmp.contains("GCamera:");

    let ftyp_candidate = find_trailing_mp4(data);

    // Work out where the video starts, preferring explicit XMP offsets.
    let mut start: Option<(usize, String)> = None;
    if let Some(offset) = microvideo_offset {
        if offset > 0 && (offset as u64) < data.len() as u64 {
            let cand = data.len() - offset as usize;
            start = looks_like_mp4_start(data, cand);
        }
    }
    if start.is_none() {
        if let Some(len) = container_len {
            if len > 0 && len < data.len() as u64 {
                let cand = data.len() - len as usize;
                start = looks_like_mp4_start(data, cand);
            }
        }
    }
    if start.is_none() {
        start = ftyp_candidate.clone();
    }
    if !has_xmp_marker && ftyp_candidate.is_none() {
        return None;
    }
    let (video_start, brand) = start?;
    // Only accept offsets that really begin at (or immediately before) the MP4 box chain.
    if validate_mp4_chain(data, video_start).is_none() {
        if let Some(fc) = ftyp_candidate {
            if fc.0 == video_start {
                return None;
            }
            // fall through with ftyp candidate
            let bytes: Arc<[u8]> = Arc::from(data[fc.0..].to_vec());
            let origin = motion_origin(&microvideo, &motion_photo, &xmp);
            return Some(build_motion_info(bytes, origin, fc.1, fc.0, timestamp_us, xmp_marker(
                &microvideo,
                &motion_photo,
                microvideo_offset,
                container_len,
            )));
        }
        return None;
    }
    if data.len() - video_start < 512 {
        return None;
    }

    let origin = motion_origin(&microvideo, &motion_photo, &xmp);
    let bytes: Arc<[u8]> = Arc::from(data[video_start..].to_vec());
    let marker = xmp_marker(&microvideo, &motion_photo, microvideo_offset, container_len);
    Some(build_motion_info(
        bytes,
        origin,
        brand,
        video_start,
        timestamp_us,
        marker,
    ))
}

fn motion_origin(
    microvideo: &Option<String>,
    motion_photo: &Option<String>,
    xmp: &str,
) -> MotionOrigin {
    if microvideo
        .as_deref()
        .map(|v| v == "1" || !v.is_empty())
        .unwrap_or(false)
        || xmp.contains("GCamera:MicroVideo")
    {
        MotionOrigin::Google
    } else if motion_photo
        .as_deref()
        .map(|v| v == "1" || !v.is_empty())
        .unwrap_or(false)
        || xmp.contains("MotionPhotoVersion")
    {
        MotionOrigin::Samsung
    } else {
        MotionOrigin::Generic
    }
}

fn xmp_marker(
    microvideo: &Option<String>,
    motion_photo: &Option<String>,
    offset: Option<i64>,
    container_len: Option<u64>,
) -> Option<String> {
    if microvideo.is_some() || offset.is_some() {
        Some("XMP GCamera:MicroVideo".into())
    } else if container_len.is_some() {
        Some("XMP Container:Directory video/mp4".into())
    } else if motion_photo.is_some() {
        Some("XMP MotionPhoto".into())
    } else {
        None
    }
}

fn build_motion_info(
    bytes: Arc<[u8]>,
    origin: MotionOrigin,
    brand: String,
    video_offset: usize,
    presentation_ts_us: Option<i64>,
    xmp_marker: Option<String>,
) -> MotionPhotoInfo {
    let duration_secs = parse_mp4_duration(&bytes);
    MotionPhotoInfo {
        bytes,
        origin,
        brand,
        video_offset,
        duration_secs,
        presentation_ts_us,
        xmp_marker,
    }
}

fn read_file_range(path: &Path, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    Some(buf)
}

/// Cheap pre-check so scanning a folder of ordinary JPEGs does not read every file in full.
/// Motion Photos carry XMP `GCamera:` / `MotionPhoto` markers near the start, or a trailing
/// MP4 box at the end of the file.
fn motion_hints_present(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let size = meta.len();
    if size < 4096 {
        return false;
    }
    let head_len = (size as usize).min(262_144);
    if let Some(head) = read_file_range(path, 0, head_len) {
        for marker in [
            &b"GCamera:"[..],
            &b"MotionPhoto"[..],
            &b"MicroVideo"[..],
            &b"Container:Directory"[..],
            &b"Item:Semantic"[..],
        ] {
            if find_subslice(&head, marker).is_some() {
                return true;
            }
        }
    }
    // Peek at the tail: a very small trailing MP4 starts within this window.
    let tail_len = (size as usize).min(131_072);
    if let Some(tail) = read_file_range(path, size - tail_len as u64, tail_len) {
        if let Some(pos) = find_subslice(&tail, b"ftyp") {
            let brand = tail.get(pos + 4..pos + 8).unwrap_or(b"");
            if matches!(brand, b"mp42" | b"mp41" | b"isom" | b"qt  " | b"MSNV" | b"M4V ") {
                return true;
            }
        }
    }
    false
}

/// Read a JPEG and detect embedded Motion Photo video bytes.
pub fn detect_motion_photo(path: &Path) -> Option<LivePhoto> {
    let ext = extension_lower(path);
    if !matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif") {
        return None;
    }
    if !motion_hints_present(path) {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    detect_motion_photo_bytes(&data).map(LivePhoto::from_embedded)
}

// ---------------------------------------------------------------------------------------------
// Duration probing
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

fn hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    hide_console(&mut cmd);
    cmd
}

/// Probe a video's duration with ffprobe, falling back to scanning `mvhd` in the file.
pub fn probe_video_duration(path: &Path) -> Option<f64> {
    if wait_for_ffmpeg(Duration::from_secs(15)).is_ok() {
        let mut cmd = hidden_command(&ffprobe_path());
        cmd.args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path);
        if let Ok(output) = cmd.output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Ok(secs) = text.trim().parse::<f64>() {
                    if secs.is_finite() && secs > 0.0 {
                        return Some(secs);
                    }
                }
            }
        }
    }
    let data = std::fs::read(path).ok()?;
    parse_mp4_duration(&data)
}

// ---------------------------------------------------------------------------------------------
// Live playback engine
// ---------------------------------------------------------------------------------------------

/// RGBA frame decoded from the paired video or embedded Motion Photo.
#[derive(Clone)]
pub struct LiveFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum LiveEvent {
    Frame(LiveFrame),
    Error(String),
}

pub struct LiveSession {
    stop: Arc<AtomicBool>,
    video_child: Arc<Mutex<Option<FfmpegChild>>>,
    audio_stop: Option<mpsc::Sender<()>>,
    _temp: Option<Arc<tempfile::NamedTempFile>>,
}

impl LiveSession {
    fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(tx) = &self.audio_stop {
            let _ = tx.send(());
        }
        let child = self
            .video_child
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Computes an even, FFmpeg-friendly overlay size with the same aspect as the still image.
pub fn live_target_size(aspect: f32, max_edge: u32) -> (u32, u32) {
    let aspect = if aspect.is_finite() && aspect > 0.02 {
        aspect
    } else {
        16.0 / 9.0
    };
    let max = max_edge.max(64) as f32;
    let (w, h) = if aspect >= 1.0 {
        (max, max / aspect)
    } else {
        (max * aspect, max)
    };
    let even = |v: f32| -> u32 {
        let r = v.round().max(2.0) as u32;
        (r - (r % 2)).max(2)
    };
    (even(w), even(h))
}

/// State machine for the hover/hold LIVE playback.
///
/// `opacity` is the cross-fade weight of the video over the still (0 = still, 1 = video).
pub struct LivePlayer {
    session: Option<LiveSession>,
    rx: Option<Receiver<LiveEvent>>,
    frame: Option<LiveFrame>,
    frame_seq: u64,
    opacity: f32,
    active: bool,
    failed: bool,
    error: Option<String>,
    audio_note: Option<String>,
}

impl Default for LivePlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl LivePlayer {
    pub const FADE_IN_SECS: f32 = 0.18;
    pub const FADE_OUT_SECS: f32 = 0.3;
    pub const MAX_EDGE: u32 = 960;

    pub fn new() -> Self {
        Self {
            session: None,
            rx: None,
            frame: None,
            frame_seq: 0,
            opacity: 0.0,
            active: false,
            failed: false,
            error: None,
            audio_note: None,
        }
    }

    pub fn frame(&self) -> Option<&LiveFrame> {
        self.frame.as_ref()
    }

    /// Monotonic counter incremented for every newly decoded video frame.
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    pub fn opacity(&self) -> f32 {
        self.opacity
    }

    #[allow(dead_code)]
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[allow(dead_code)]
    pub fn audio_note(&self) -> Option<&str> {
        self.audio_note.as_deref()
    }

    /// Stop playback immediately and clear all state (used when changing item).
    pub fn reset(&mut self) {
        self.stop_session();
        self.opacity = 0.0;
        self.active = false;
        self.failed = false;
        self.error = None;
        self.audio_note = None;
    }

    fn stop_session(&mut self) {
        self.rx = None;
        if let Some(session) = self.session.take() {
            session.shutdown();
        }
        self.frame = None;
    }

    /// Advance the player. Returns `true` while a repaint is needed (playing or fading).
    ///
    /// * `want_active` — the pointer hovers/holds the LIVE pill, or playback is pinned.
    /// * `live` — Live Photo of the current viewer item.
    /// * `aspect` — width / height of the displayed still, to size video frames correctly.
    pub fn update(
        &mut self,
        dt: f32,
        want_active: bool,
        live: Option<&LivePhoto>,
        aspect: f32,
    ) -> bool {
        let dt = dt.clamp(0.0, 0.1);
        self.active = want_active && live.is_some();

        if self.active && self.session.is_none() && !self.failed {
            if let Some(live) = live {
                let dims = live_target_size(aspect, Self::MAX_EDGE);
                match self.start(live, dims) {
                    Ok(()) => {
                        self.error = None;
                        self.audio_note = None;
                    }
                    Err(err) => {
                        self.failed = true;
                        self.error = Some(err);
                    }
                }
            }
        }

        if self.session.is_some() {
            self.poll_events();
        }

        let target = if self.active && self.frame.is_some() && self.error.is_none() {
            1.0
        } else {
            0.0
        };
        if (self.opacity - target).abs() > f32::EPSILON {
            if self.opacity < target {
                self.opacity = (self.opacity + dt / Self::FADE_IN_SECS).min(target);
            } else {
                self.opacity = (self.opacity - dt / Self::FADE_OUT_SECS).max(target);
            }
        }
        if !self.active && self.opacity <= 0.001 {
            if self.session.is_some() {
                self.stop_session();
            }
            self.opacity = 0.0;
            self.failed = false;
            self.error = None;
            self.audio_note = None;
        }
        // Clear transient audio notes once playback stops.
        if self.active || self.opacity > 0.0 {
            true
        } else {
            false
        }
    }

    fn poll_events(&mut self) {
        let Some(rx) = &self.rx else {
            return;
        };
        for _ in 0..12 {
            match rx.try_recv() {
                Ok(LiveEvent::Frame(frame)) => {
                    self.frame = Some(frame);
                    self.frame_seq = self.frame_seq.wrapping_add(1);
                }
                Ok(LiveEvent::Error(err)) => {
                    self.error = Some(err);
                    self.failed = true;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    // The video thread closed its channel. If we did not stop it, surface the
                    // failure instead of hanging on a blank overlay.
                    if !self.failed && self.error.is_none() {
                        self.error = Some("Live Photo video stream ended unexpectedly.".into());
                        self.failed = true;
                    }
                    return;
                }
            }
        }
    }

    fn start(&mut self, live: &LivePhoto, dims: (u32, u32)) -> Result<(), String> {
        self.stop_session();
        self.failed = false;
        self.error = None;
        let (path, temp_guard) = resolve_source(live)?;
        let (width, height) = (dims.0.max(2), dims.1.max(2));
        let (tx, rx): (SyncSender<LiveEvent>, Receiver<LiveEvent>) = mpsc::sync_channel(3);
        let stop = Arc::new(AtomicBool::new(false));
        let video_child: Arc<Mutex<Option<FfmpegChild>>> = Arc::new(Mutex::new(None));

        // Video thread: ffmpeg-sidecar -> RGBA stdout pipe, paced at ~30 fps.
        {
            let tx = tx.clone();
            let stop = stop.clone();
            let slot = video_child.clone();
            let path = path.clone();
            let guard = temp_guard.clone();
            std::thread::Builder::new()
                .name("live-video".into())
                .spawn(move || {
                    video_thread(path, width, height, tx, stop, slot, guard);
                })
                .map_err(|e| format!("Could not start Live Photo thread: {e}"))?;
        }

        // Audio thread: ffmpeg extracts a WAV, rodio plays it looped while visible.
        let audio_stop = spawn_audio_thread(path, temp_guard.clone());
        drop(tx);

        self.session = Some(LiveSession {
            stop,
            video_child,
            audio_stop,
            _temp: temp_guard,
        });
        self.rx = Some(rx);
        Ok(())
    }
}

impl Drop for LivePlayer {
    fn drop(&mut self) {
        self.stop_session();
    }
}

/// Resolve a Live Photo into a real video file path (embedded bytes go to a temp `.mp4`).
fn resolve_source(live: &LivePhoto) -> Result<(PathBuf, Option<Arc<tempfile::NamedTempFile>>), String> {
    match &live.source {
        LiveSource::PairedVideo(path) => {
            if !path.exists() {
                return Err(format!(
                    "Paired video is missing: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("video")
                ));
            }
            Ok((path.clone(), None))
        }
        LiveSource::MotionPhoto(info) => {
            wait_for_ffmpeg(Duration::from_secs(90)).map_err(|e| e.to_string())?;
            let mut temp = tempfile::Builder::new()
                .prefix("lumina-motion-")
                .suffix(".mp4")
                .tempfile()
                .map_err(|e| format!("Could not create temporary video file: {e}"))?;
            temp.write_all(&info.bytes)
                .map_err(|e| format!("Could not write embedded video: {e}"))?;
            temp.flush()
                .map_err(|e| format!("Could not flush embedded video: {e}"))?;
            let path = temp.path().to_path_buf();
            Ok((path, Some(Arc::new(temp))))
        }
    }
}

fn kill_child_slot(slot: &Arc<Mutex<Option<FfmpegChild>>>) {
    let child = slot.lock().ok().and_then(|mut g| g.take());
    if let Some(mut child) = child {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Decode video frames with `ffmpeg-sidecar` into a fixed-size RGBA stdout pipe.
fn video_thread(
    path: PathBuf,
    width: u32,
    height: u32,
    tx: SyncSender<LiveEvent>,
    stop: Arc<AtomicBool>,
    slot: Arc<Mutex<Option<FfmpegChild>>>,
    _guard: Option<Arc<tempfile::NamedTempFile>>,
) {
    if stop.load(Ordering::SeqCst) {
        return;
    }
    if let Err(err) = wait_for_ffmpeg(Duration::from_secs(90)) {
        let _ = tx.try_send(LiveEvent::Error(err.to_string()));
        return;
    }
    if stop.load(Ordering::SeqCst) {
        return;
    }

    let vf = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black"
    );
    let mut cmd = FfmpegCommand::new();
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-stream_loop",
        "-1",
        "-i",
    ])
    .arg(&path)
    .args([
        "-an",
        "-sn",
        "-dn",
        "-vf",
        &vf,
        "-r",
        "30",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgba",
        "pipe:1",
    ]);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = tx.try_send(LiveEvent::Error(format!(
                "Could not start FFmpeg for the Live Photo: {err}"
            )));
            return;
        }
    };
    let Some(mut stdout) = child.take_stdout() else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = tx.try_send(LiveEvent::Error(
            "FFmpeg did not expose a stdout pipe for the Live Photo.".into(),
        ));
        return;
    };
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(child);
    }
    if stop.load(Ordering::SeqCst) {
        kill_child_slot(&slot);
        return;
    }

    let frame_bytes = width as usize * height as usize * 4;
    let mut buf = vec![0u8; frame_bytes];
    let frame_interval = Duration::from_millis(33);
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match stdout.read_exact(&mut buf) {
            Ok(()) => {
                let frame = LiveFrame {
                    width,
                    height,
                    rgba: buf.clone(),
                };
                match tx.try_send(LiveEvent::Frame(frame)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {} // drop a late frame, keep real-time
                    Err(TrySendError::Disconnected(_)) => break,
                }
                // Pace ffmpeg's output to real time. Sleeping in small steps keeps stop
                // responsive when the user releases the LIVE pill.
                let mut remaining = frame_interval;
                while !remaining.is_zero() && !stop.load(Ordering::SeqCst) {
                    let step = remaining.min(Duration::from_millis(6));
                    std::thread::sleep(step);
                    remaining = remaining.saturating_sub(step);
                }
            }
            Err(err) => {
                if !stop.load(Ordering::SeqCst) {
                    let _ = tx.try_send(LiveEvent::Error(format!(
                        "Live Photo video decode failed: {err}"
                    )));
                }
                break;
            }
        }
    }
    // Make sure the child is gone, whether we were stopped or ended on our own.
    kill_child_slot(&slot);
}

#[cfg(windows)]
fn spawn_audio_thread(
    video_path: PathBuf,
    guard: Option<Arc<tempfile::NamedTempFile>>,
) -> Option<mpsc::Sender<()>> {
    let (tx, rx) = mpsc::channel::<()>();
    std::thread::Builder::new()
        .name("live-audio".into())
        .spawn(move || {
            let _guard = guard;
            audio_thread_windows(video_path, rx);
        })
        .ok()?;
    Some(tx)
}

#[cfg(not(windows))]
fn spawn_audio_thread(
    _video_path: PathBuf,
    _guard: Option<Arc<tempfile::NamedTempFile>>,
) -> Option<mpsc::Sender<()>> {
    // Audio playback is bound to WASAPI through rodio in the Windows build. The Linux
    // build is kept free of the ALSA C dependency so it can be compiled anywhere.
    None
}

#[cfg(windows)]
fn audio_thread_windows(video_path: PathBuf, rx: Receiver<()>) {
    // Let FFmpeg extract whatever soundtrack the MOV/MP4 has (AAC, PCM, ALAC, ...) into
    // PCM WAV, then let rodio decode and loop it. Errors are intentionally silent: a
    // silent Live Photo should still play its video.
    let Ok(wav) = tempfile::Builder::new()
        .prefix("lumina-live-audio-")
        .suffix(".wav")
        .tempfile()
    else {
        return;
    };
    let mut cmd = hidden_command(&ffmpeg_path());
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(&video_path)
        .args(["-vn", "-ac", "2", "-ar", "44100", "-c:a", "pcm_s16le"])
        .arg(wav.path());
    let Ok(mut child) = cmd.spawn() else {
        return;
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Err(RecvTimeoutError::Timeout) => match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        return; // no audio track or unsupported codec
                    }
                    break;
                }
                Ok(None) => {}
                Err(_) => return,
            },
        }
    }
    play_wav_loop_windows(wav, rx);
}

#[cfg(windows)]
fn play_wav_loop_windows(wav: tempfile::NamedTempFile, rx: Receiver<()>) {
    use rodio::{Decoder, DeviceSinkBuilder, Player, Source};
    use std::fs::File;
    use std::io::BufReader;

    let Ok(sink) = DeviceSinkBuilder::open_default_sink() else {
        return;
    };
    let player = Player::connect_new(sink.mixer());
    let Ok(file) = File::open(wav.path()) else {
        return;
    };
    let Ok(decoder) = Decoder::new_wav(BufReader::new(file)) else {
        return;
    };
    player.append(decoder.repeat_infinite());
    player.set_volume(0.85);
    loop {
        match rx.recv_timeout(Duration::from_millis(60)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if player.empty() {
                    break;
                }
            }
        }
    }
    player.stop();
    drop(player);
    drop(sink);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn box_bytes(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    fn mvhd_v0(timescale: u32, duration: u32) -> Vec<u8> {
        let mut payload = vec![0u8; 100];
        payload[0] = 0; // version 0
        payload[12..16].copy_from_slice(&timescale.to_be_bytes());
        payload[16..20].copy_from_slice(&duration.to_be_bytes());
        box_bytes(b"mvhd", &payload)
    }

    #[test]
    fn parses_xmp_attributes_and_elements() {
        let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF><rdf:Description
            GCamera:MicroVideo="1" GCamera:MicroVideoOffset="2048"
            GCamera:MicroVideoPresentationTimestampUs="1500000">
            <Container:Directory><rdf:Seq><rdf:li Container:Item Item:Mime="image/jpeg" Item:Semantic="Primary"/><rdf:li Container:Item Item:Mime="video/mp4" Item:Length="777" Item:Semantic="MotionPhoto"/></rdf:Seq></Container:Directory>
            </rdf:Description></rdf:RDF></x:xmpmeta>"#;
        assert_eq!(attr_value(xmp, "MicroVideo"), Some("1"));
        assert_eq!(attr_value(xmp, "MicroVideoOffset"), Some("2048"));
        assert_eq!(attr_value(xmp, "MicroVideoPresentationTimestampUs"), Some("1500000"));
        assert_eq!(container_video_length(xmp), Some(777));
        assert_eq!(element_value("<a:Model>Pixel 9</a:Model>", "Model"), Some("Pixel 9"));
    }

    #[test]
    fn detects_appended_motion_photo() {
        let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF><rdf:Description xmlns:GCamera="http://ns.google.com/photos/1.0/camera/" GCamera:MicroVideo="1" GCamera:MicroVideoOffset="0000000000"/></rdf:RDF></x:xmpmeta>"#;
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let len = (xmp.len() + 2) as u16;
        jpeg.extend_from_slice(&len.to_be_bytes());
        jpeg.extend_from_slice(xmp);
        // Detection requires a realistic file size (> 4 KiB), like any real Motion Photo.
        jpeg.extend_from_slice(&[0u8; 4600]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        // Build a small MP4: ftyp + free (padding) + moov(mvhd).
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(b"mp42");
        ftyp_payload.extend_from_slice(&[0, 0, 0, 0]);
        ftyp_payload.extend_from_slice(b"mp42isom");
        let mut video = box_bytes(b"ftyp", &ftyp_payload);
        video.extend_from_slice(&box_bytes(b"free", &[0u8; 600]));
        let mvhd = mvhd_v0(1000, 2500);
        video.extend_from_slice(&box_bytes(b"moov", &mvhd));
        let video_start = jpeg.len() + 16;
        jpeg.extend_from_slice(&[0u8; 16]);
        jpeg.extend_from_slice(&video);
        // Update MicroVideoOffset (fixed width, so lengths do not change) to point at the MP4.
        let offset = jpeg.len() - video_start;
        let needle = b"MicroVideoOffset=\"0000000000\"";
        let replacement = format!("MicroVideoOffset=\"{offset:010}\"");
        let pos = find_subslice(&jpeg, needle).unwrap();
        jpeg.splice(pos..pos + needle.len(), replacement.bytes());

        let info = detect_motion_photo_bytes(&jpeg).expect("motion photo should be detected");
        assert_eq!(info.origin, MotionOrigin::Google);
        assert_eq!(info.brand, "mp42");
        assert_eq!(info.bytes.len(), video.len());
        assert_eq!(info.video_offset, video_start);
        assert!((info.duration_secs.unwrap() - 2.5).abs() < 1e-6);

        // The path-based detector (with its cheap head/tail pre-check) must find the same video.
        let dir = tempfile::tempdir().unwrap();
        let motion_path = dir.path().join("MVIMG_0001.jpg");
        std::fs::write(&motion_path, &jpeg).unwrap();
        let live = detect_motion_photo(&motion_path).expect("path detection");
        match live.source {
            LiveSource::MotionPhoto(m) => {
                assert_eq!(m.video_offset, video_start);
                assert_eq!(m.bytes.len(), video.len());
            }
            other => panic!("unexpected source: {other:?}"),
        }

        // A plain JPEG-like file without Motion Photo markers is rejected before any full read.
        let plain_path = dir.path().join("PLAIN_0001.jpg");
        let mut plain = vec![0xFF, 0xD8, 0xFF, 0xE0];
        plain.extend_from_slice(&[0u8; 6000]);
        std::fs::write(&plain_path, &plain).unwrap();
        assert!(detect_motion_photo(&plain_path).is_none());
    }

    #[test]
    fn pairs_by_stem_preferring_heic_and_mov() {
        let stills = vec![
            PathBuf::from("C:/photos/IMG_001.JPG"),
            PathBuf::from("C:/photos/IMG_001.HEIC"),
            PathBuf::from("C:/photos/IMG_002.JPG"),
        ];
        let videos = vec![
            PathBuf::from("C:/photos/IMG_001.MOV"),
            PathBuf::from("C:/photos/IMG_002.mp4"),
            PathBuf::from("C:/photos/IMG_099.MOV"),
        ];
        let pairs = pair_folder(&stills, &videos);
        assert_eq!(pairs.len(), 2);
        assert_eq!(
            pairs.get(&PathBuf::from("C:/photos/IMG_001.HEIC")),
            Some(&PathBuf::from("C:/photos/IMG_001.MOV"))
        );
        assert!(!pairs.contains_key(&PathBuf::from("C:/photos/IMG_001.JPG")));
        assert!(!pairs.values().any(|v| v.ends_with("IMG_099.MOV")));
    }

    #[test]
    fn target_size_is_even_and_keeps_aspect() {
        let (w, h) = live_target_size(16.0 / 9.0, 960);
        assert_eq!((w % 2, h % 2), (0, 0));
        assert!(w <= 960 && h <= 960);
        let (pw, ph) = live_target_size(3.0 / 4.0, 960);
        assert_eq!(pw, 720);
        assert_eq!(ph, 960);
    }

}
