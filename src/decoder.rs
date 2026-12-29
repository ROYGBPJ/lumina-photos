//! Image and animation decoding engine.
//!
//! * Standard / legacy stills: the `image` crate (all pure-Rust format features enabled).
//! * Animated images: `gif` (GIF), `png` (APNG, including disposal ops) and the
//!   `image` WebP animation decoder.
//! * Camera RAW: `rawler` (embedded previews for thumbnails, full sensor development on open).
//! * HEIC / HEIF / HIF / AVIF / JXL: `ffmpeg-sidecar`, decoding raw RGBA frames through stdout.
//! * EXIF orientation (1..=8) is parsed with `kamadak-exif` and applied losslessly before
//!   anything is cached or displayed.

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use exif::{In, Tag};
use ffmpeg_sidecar::command::FfmpegCommand;
use ffmpeg_sidecar::event::{FfmpegEvent, LogLevel};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::codecs::webp::{WebPDecoder, WebPEncoder};
use image::imageops::FilterType;
use image::{
    DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Rgba, RgbaImage,
};
use rawler::decoders::RawDecodeParams;
use rawler::imgop::develop::RawDevelop;
use rawler::rawsource::RawSource;

// ---------------------------------------------------------------------------------------------
// Format registries
// ---------------------------------------------------------------------------------------------

/// Camera RAW extensions handled by `rawler`.
pub const RAW_EXTENSIONS: &[&str] = &[
    "cr2", "cr3", "nef", "arw", "dng", "raf", "orf", "rw2", "pef", "nrw", "srw", "crw", "iiq",
    "erf", "kdc", "mrw", "mef", "mos", "dcr", "dcs", "3fr", "fff",
];

/// Next-generation still formats decoded through the FFmpeg sidecar.
pub const SIDECAR_EXTENSIONS: &[&str] = &["heic", "heif", "hif", "avif", "jxl"];

/// Traditional still formats handled by the `image` crate.
pub const STANDARD_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "jfif", "png", "apng", "bmp", "ico", "tga", "tif", "tiff", "qoi", "dds",
    "hdr", "exr", "gif", "webp",
];

/// Upper bound for decoded canvas allocations (guards against decompression bombs).
const MAX_CANVAS_PIXELS: u64 = 320_000_000;

// ---------------------------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum DecodeError {
    Unsupported(String),
    Io(String),
    Decode(String),
    Ffmpeg(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(m) => write!(f, "Unsupported format: {m}"),
            Self::Io(m) => write!(f, "I/O error: {m}"),
            Self::Decode(m) => write!(f, "Decode error: {m}"),
            Self::Ffmpeg(m) => write!(f, "FFmpeg error: {m}"),
        }
    }
}

impl std::error::Error for DecodeError {}

impl From<std::io::Error> for DecodeError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

impl From<image::ImageError> for DecodeError {
    fn from(e: image::ImageError) -> Self {
        Self::Decode(e.to_string())
    }
}

pub type DecodeResult<T> = std::result::Result<T, DecodeError>;

/// Per-frame disposal strategy (kept for playback bookkeeping and the inspector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposal {
    Keep,
    Background,
    Previous,
    #[allow(dead_code)]
    Unknown,
}

impl Disposal {
    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => "Keep",
            Self::Background => "Restore background",
            Self::Previous => "Restore previous",
            Self::Unknown => "Unspecified",
        }
    }
}

/// One fully composited animation frame.
#[derive(Debug, Clone)]
pub struct AnimFrame {
    /// Full canvas RGBA frame (already composited and orientation corrected).
    pub image: RgbaImage,
    /// Delay to the next frame in milliseconds, exactly as stored in the file.
    pub delay_ms: u32,
    /// Disposal method that followed this frame in the source file.
    pub disposal: Disposal,
}

impl AnimFrame {
    /// Delay used for scheduling; zero-delay frames use the usual 100 ms fallback.
    pub fn effective_delay_ms(&self) -> u32 {
        if self.delay_ms == 0 {
            100
        } else {
            self.delay_ms
        }
    }
}

/// Decoded animation stream.
#[derive(Debug, Clone)]
pub struct Animation {
    pub format: String,
    pub frames: Vec<AnimFrame>,
    /// `None` means loop forever. `Some(n)` means play the sequence `n` times in total.
    pub loop_count: Option<u32>,
}

impl Animation {
    pub fn total_duration_ms(&self) -> u64 {
        self.frames
            .iter()
            .map(|f| f.effective_delay_ms() as u64)
            .sum()
    }

    pub fn average_fps(&self) -> f32 {
        let total = self.total_duration_ms() as f32;
        if total <= 0.0 {
            0.0
        } else {
            self.frames.len() as f32 * 1000.0 / total
        }
    }

    pub fn loop_label(&self) -> String {
        match self.loop_count {
            None => "Infinite".to_string(),
            Some(1) => "Play once".to_string(),
            Some(n) => format!("{n} plays"),
        }
    }
}

/// Technical description of the decoded pixels. Shown in the inspector.
#[derive(Debug, Clone)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    /// Bits per channel of the decoded source (8, 16 or 32 for float HDR/EXR).
    pub bit_depth: u8,
    pub color_model: String,
    pub color_space: String,
    pub icc_profile: Option<String>,
    /// Human readable format / decoder label.
    pub format_label: String,
    /// EXIF orientation found in the file (1 when absent).
    pub exif_orientation: u8,
}

impl Default for ImageMeta {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            bit_depth: 8,
            color_model: "RGBA".into(),
            color_space: "Untagged (sRGB assumed)".into(),
            icc_profile: None,
            format_label: "Image".into(),
            exif_orientation: 1,
        }
    }
}

/// A fully decoded image (first frame for animations), already auto-oriented.
#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub image: RgbaImage,
    pub meta: ImageMeta,
    pub animation: Option<Animation>,
}

// ---------------------------------------------------------------------------------------------
// Format helpers
// ---------------------------------------------------------------------------------------------

pub fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn is_raw_extension(ext: &str) -> bool {
    RAW_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn is_sidecar_extension(ext: &str) -> bool {
    SIDECAR_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn is_standard_extension(ext: &str) -> bool {
    STANDARD_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

/// True when Lumina can open this file as a still or animated image.
pub fn is_supported_image(path: &Path) -> bool {
    let ext = extension_lower(path);
    is_raw_extension(&ext) || is_sidecar_extension(&ext) || is_standard_extension(&ext)
}

pub fn format_label(ext: &str) -> String {
    match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG".into(),
        "png" => "PNG".into(),
        "apng" => "APNG".into(),
        "bmp" => "BMP".into(),
        "ico" => "ICO".into(),
        "tga" => "TGA".into(),
        "tif" | "tiff" => "TIFF".into(),
        "qoi" => "QOI".into(),
        "dds" => "DDS".into(),
        "hdr" => "Radiance HDR".into(),
        "exr" => "OpenEXR".into(),
        "gif" => "GIF".into(),
        "webp" => "WebP".into(),
        "heic" => "HEIC".into(),
        "heif" | "hif" => "HEIF".into(),
        "avif" => "AVIF".into(),
        "jxl" => "JPEG XL".into(),
        "cr2" => "Canon CR2".into(),
        "cr3" => "Canon CR3".into(),
        "crw" => "Canon CRW".into(),
        "nef" => "Nikon NEF".into(),
        "nrw" => "Nikon NRW".into(),
        "arw" => "Sony ARW".into(),
        "dng" => "Adobe DNG".into(),
        "raf" => "Fujifilm RAF".into(),
        "orf" => "Olympus ORF".into(),
        "rw2" => "Panasonic RW2".into(),
        "pef" => "Pentax PEF".into(),
        "srw" => "Samsung SRW".into(),
        "iiq" => "Phase One IIQ".into(),
        "erf" => "Epson ERF".into(),
        "kdc" => "Kodak KDC".into(),
        "mrw" => "Minolta MRW".into(),
        "mef" => "Mamiya MEF".into(),
        "mos" => "Leaf MOS".into(),
        "dcr" | "dcs" => "Kodak DCR/DCS".into(),
        "3fr" => "Hasselblad 3FR".into(),
        "fff" => "Hasselblad FFF".into(),
        other => other.to_ascii_uppercase(),
    }
}

// ---------------------------------------------------------------------------------------------
// FFmpeg sidecar bootstrap
// ---------------------------------------------------------------------------------------------

/// State of the FFmpeg sidecar used for HEIC/HEIF/HIF/AVIF/JXL and Live Photo video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FfmpegStatus {
    Checking,
    Downloading { downloaded: u64, total: u64 },
    Ready,
    Failed(String),
}

struct FfmpegBootstrap {
    status: Mutex<FfmpegStatus>,
    ready: Condvar,
}

fn ffmpeg_state() -> &'static FfmpegBootstrap {
    static STATE: OnceLock<FfmpegBootstrap> = OnceLock::new();
    STATE.get_or_init(|| FfmpegBootstrap {
        status: Mutex::new(FfmpegStatus::Checking),
        ready: Condvar::new(),
    })
}

fn set_ffmpeg_status(status: FfmpegStatus) {
    let state = ffmpeg_state();
    if let Ok(mut guard) = state.status.lock() {
        *guard = status;
        state.ready.notify_all();
    }
}

pub fn ffmpeg_status() -> FfmpegStatus {
    ffmpeg_state()
        .status
        .lock()
        .map(|g| g.clone())
        .unwrap_or(FfmpegStatus::Checking)
}

/// Start locating (or downloading) the FFmpeg sidecar once, in the background.
///
/// `ffmpeg-sidecar` places the downloaded binary next to the running executable.
/// Nothing in this application links FFmpeg at compile time.
pub fn start_ffmpeg_bootstrap() {
    static START: Once = Once::new();
    START.call_once(|| {
        std::thread::Builder::new()
            .name("ffmpeg-bootstrap".into())
            .spawn(|| {
                if ffmpeg_sidecar::command::ffmpeg_is_installed() {
                    set_ffmpeg_status(FfmpegStatus::Ready);
                    return;
                }
                set_ffmpeg_status(FfmpegStatus::Downloading {
                    downloaded: 0,
                    total: 0,
                });
                let outcome = std::panic::catch_unwind(|| {
                    ffmpeg_sidecar::download::auto_download_with_progress(|event| {
                        use ffmpeg_sidecar::download::FfmpegDownloadProgressEvent as E;
                        match event {
                            E::Downloading {
                                downloaded_bytes,
                                total_bytes,
                            } => set_ffmpeg_status(FfmpegStatus::Downloading {
                                downloaded: downloaded_bytes,
                                total: total_bytes,
                            }),
                            E::UnpackingArchive => {
                                set_ffmpeg_status(FfmpegStatus::Downloading {
                                    downloaded: 1,
                                    total: 1,
                                });
                            }
                            E::Starting | E::Done => {}
                        }
                    })
                });
                match outcome {
                    Ok(Ok(())) if ffmpeg_sidecar::command::ffmpeg_is_installed() => {
                        set_ffmpeg_status(FfmpegStatus::Ready)
                    }
                    Ok(Ok(())) => set_ffmpeg_status(FfmpegStatus::Failed(
                        "FFmpeg could not be found after setup.".into(),
                    )),
                    Ok(Err(e)) => {
                        set_ffmpeg_status(FfmpegStatus::Failed(format!("{e:#}")))
                    }
                    Err(_) => set_ffmpeg_status(FfmpegStatus::Failed(
                        "FFmpeg setup stopped unexpectedly.".into(),
                    )),
                }
            })
            .ok();
    });
}

/// Wait until FFmpeg is usable. Returns an error when the bootstrap failed or timed out.
pub fn wait_for_ffmpeg(timeout: Duration) -> DecodeResult<()> {
    start_ffmpeg_bootstrap();
    let state = ffmpeg_state();
    let deadline = Instant::now() + timeout;
    let mut guard = state
        .status
        .lock()
        .map_err(|_| DecodeError::Ffmpeg("FFmpeg status lock poisoned".into()))?;
    loop {
        match &*guard {
            FfmpegStatus::Ready => return Ok(()),
            FfmpegStatus::Failed(reason) => {
                return Err(DecodeError::Ffmpeg(format!(
                    "FFmpeg is not available ({reason}). Install FFmpeg or place ffmpeg.exe beside Lumina."
                )))
            }
            FfmpegStatus::Checking | FfmpegStatus::Downloading { .. } => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(DecodeError::Ffmpeg(
                        "FFmpeg sidecar is still being prepared. Try again in a moment.".into(),
                    ));
                }
                let (g, _) = state
                    .ready
                    .wait_timeout(guard, (deadline - now).min(Duration::from_millis(500)))
                    .map_err(|_| DecodeError::Ffmpeg("FFmpeg status lock poisoned".into()))?;
                guard = g;
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// EXIF, orientation, ICC helpers
// ---------------------------------------------------------------------------------------------

/// Read EXIF metadata using `kamadak-exif`'s container parser (JPEG, TIFF, PNG, WebP, HEIF...).
pub fn read_exif(path: &Path) -> Option<exif::Exif> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut exif_reader = exif::Reader::new();
    exif_reader.continue_on_error(true);
    exif_reader.read_from_container(&mut reader).ok()
}

#[allow(dead_code)]
fn read_exif_from_bytes(bytes: &[u8]) -> Option<exif::Exif> {
    let mut cursor = Cursor::new(bytes);
    let mut exif_reader = exif::Reader::new();
    exif_reader.continue_on_error(true);
    exif_reader.read_from_container(&mut cursor).ok()
}

/// Parse the EXIF orientation tag (1..=8).
pub fn orientation_from_exif(exif: &exif::Exif) -> Option<u8> {
    let field = exif.get_field(Tag::Orientation, In::PRIMARY)?;
    let value = field.value.get_uint(0)? as u8;
    (1..=8).contains(&value).then_some(value)
}

/// Read the EXIF orientation from a file, defaulting to `None` when absent/unreadable.
pub fn read_exif_orientation(path: &Path) -> Option<u8> {
    read_exif(path).and_then(|e| orientation_from_exif(&e))
}

fn color_space_from_exif(exif: &exif::Exif) -> Option<String> {
    let value = exif
        .get_field(Tag::ColorSpace, In::PRIMARY)?
        .value
        .get_uint(0)?;
    match value {
        1 => Some("sRGB".into()),
        2 => Some("Adobe RGB".into()),
        0xFFFF => Some("Uncalibrated".into()),
        other => Some(format!("EXIF ColorSpace {other}")),
    }
}

/// Losslessly apply an EXIF orientation (1..=8) using exact pixel moves.
///
/// 2/4 are flips, 3/6/8 are 180°/90°/270° rotations and 5/7 are the two transpose
/// variants. No interpolation is used, so the operation is lossless.
pub fn apply_orientation(src: &RgbaImage, orientation: u8) -> RgbaImage {
    if !(2..=8).contains(&orientation) {
        return src.clone();
    }
    let sw = src.width() as usize;
    let sh = src.height() as usize;
    let (dw, dh) = if orientation >= 5 { (sh, sw) } else { (sw, sh) };
    let source = src.as_raw();
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        for dx in 0..dw {
            // (sx, sy) in the stored image that ends up at displayed pixel (dx, dy).
            let (sx, sy) = match orientation {
                2 => (sw - 1 - dx, dy),
                3 => (sw - 1 - dx, sh - 1 - dy),
                4 => (dx, sh - 1 - dy),
                5 => (dy, dx),
                6 => (dy, sh - 1 - dx),
                7 => (sw - 1 - dy, sh - 1 - dx),
                8 => (sw - 1 - dy, dx),
                _ => (dx, dy),
            };
            let si = (sy * sw + sx) * 4;
            let di = (dy * dw + dx) * 4;
            out[di..di + 4].copy_from_slice(&source[si..si + 4]);
        }
    }
    RgbaImage::from_raw(dw as u32, dh as u32, out).unwrap_or_else(|| src.clone())
}

fn extract_icc_profile(path: &Path, ext: &str) -> Option<Vec<u8>> {
    match ext {
        "jpg" | "jpeg" | "jpe" | "jfif" => {
            let data = std::fs::read(path).ok()?;
            icc_from_jpeg(&data)
        }
        "png" | "apng" => {
            let data = std::fs::read(path).ok()?;
            icc_from_png(&data)
        }
        "webp" => {
            let data = std::fs::read(path).ok()?;
            icc_from_webp(&data)
        }
        _ => None,
    }
}

fn icc_from_jpeg(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut pos = 2usize;
    let mut chunks: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut expected = 0u8;
    while pos + 4 <= data.len() {
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        // Skip fill bytes.
        let mut marker_pos = pos + 1;
        while marker_pos < data.len() && data[marker_pos] == 0xFF {
            marker_pos += 1;
        }
        if marker_pos >= data.len() {
            break;
        }
        let marker = data[marker_pos];
        pos = marker_pos + 1;
        if marker == 0xD9 || marker == 0xDA {
            break; // EOI or start of scan
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if pos + 2 > data.len() {
            break;
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if len < 2 || pos + len > data.len() {
            break;
        }
        let payload = &data[pos + 2..pos + len];
        if marker == 0xE2 && payload.starts_with(b"ICC_PROFILE\0") && payload.len() >= 14 {
            let seq = payload[12];
            let count = payload[13];
            if seq >= 1 && count >= 1 {
                expected = count;
                chunks.push((seq, payload[14..].to_vec()));
            }
        }
        pos += len;
    }
    if chunks.is_empty() {
        return None;
    }
    chunks.sort_by_key(|(seq, _)| *seq);
    if expected > 0 && chunks.len() < expected as usize {
        // Still return what we have if the profile is only partially embedded.
    }
    let mut profile = Vec::new();
    for (_, chunk) in chunks {
        profile.extend_from_slice(&chunk);
    }
    (profile.len() > 128).then_some(profile)
}

fn icc_from_png(data: &[u8]) -> Option<Vec<u8>> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if !data.starts_with(SIG) {
        return None;
    }
    let mut pos = 8usize;
    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes(data[pos..pos + 4].try_into().ok()?) as usize;
        let kind = &data[pos + 4..pos + 8];
        let start = pos + 8;
        let end = start.checked_add(len)?;
        if end + 4 > data.len() {
            return None;
        }
        if kind == b"iCCP" {
            let payload = &data[start..end];
            let nul = payload.iter().position(|&b| b == 0)?;
            let compressed = payload.get(nul + 2..)?; // skip name NUL + compression method
            let mut out = Vec::new();
            let mut decoder = flate2::read::ZlibDecoder::new(compressed);
            decoder.read_to_end(&mut out).ok()?;
            if out.len() > 128 {
                return Some(out);
            }
        }
        if kind == b"IDAT" || kind == b"IEND" {
            break;
        }
        pos = end + 4;
    }
    None
}

fn icc_from_webp(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let kind = &data[pos..pos + 4];
        let len = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        let end = start.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        if kind == b"ICCP" && len > 128 {
            return Some(data[start..end].to_vec());
        }
        pos = end + (len & 1);
    }
    None
}

/// Extract the human-readable profile description and colour-space name from an ICC profile.
fn icc_description(profile: &[u8]) -> Option<String> {
    if profile.len() < 132 {
        return None;
    }
    let tag_count = u32::from_be_bytes(profile[128..132].try_into().ok()?) as usize;
    let tag_count = tag_count.min(256);
    let mut desc: Option<String> = None;
    for i in 0..tag_count {
        let entry = 132 + i * 12;
        if entry + 12 > profile.len() {
            break;
        }
        let sig = &profile[entry..entry + 4];
        let offset = u32::from_be_bytes(profile[entry + 4..entry + 8].try_into().ok()?) as usize;
        let size = u32::from_be_bytes(profile[entry + 8..entry + 12].try_into().ok()?) as usize;
        if offset.checked_add(size)? > profile.len() || size < 12 {
            continue;
        }
        let tag = &profile[offset..offset + size];
        if sig == b"desc" && &tag[0..4] == b"desc" {
            // textDescriptionType (ICC v2): u32 ASCII count at +8, bytes at +12.
            let count = u32::from_be_bytes(tag[8..12].try_into().ok()?) as usize;
            let end = (12 + count).min(tag.len());
            let raw = tag[12..end]
                .split(|&b| b == 0)
                .next()
                .unwrap_or_default();
            let text = String::from_utf8_lossy(raw).trim().to_string();
            if !text.is_empty() {
                desc = Some(text);
                break;
            }
        } else if sig == b"mluc" && &tag[0..4] == b"mluc" {
            // multiLocalizedUnicodeType (ICC v4).
            let count = u32::from_be_bytes(tag[8..12].try_into().ok()?) as usize;
            if count > 0 && tag.len() >= 28 {
                let len = u32::from_be_bytes(tag[20..24].try_into().ok()?) as usize;
                let off = u32::from_be_bytes(tag[24..28].try_into().ok()?) as usize;
                if off + len <= tag.len() {
                    let units: Vec<u16> = tag[off..off + len]
                        .chunks_exact(2)
                        .map(|c| u16::from_be_bytes([c[0], c[1]]))
                        .take_while(|&u| u != 0)
                        .collect();
                    let text = String::from_utf16_lossy(&units).trim().to_string();
                    if !text.is_empty() {
                        desc = Some(text);
                        break;
                    }
                }
            }
        }
    }
    if desc.is_none() {
        let space = &profile[16..20];
        desc = Some(match space {
            b"GRAY" => "Gray ICC profile".into(),
            b"RGB " => "RGB ICC profile".into(),
            _ => "Embedded ICC profile".into(),
        });
    }
    desc.map(|d| {
        if d.chars().count() > 80 {
            let mut s: String = d.chars().take(77).collect();
            s.push_str("...");
            s
        } else {
            d
        }
    })
}

fn build_color_info(
    path: &Path,
    ext: &str,
    exif: Option<&exif::Exif>,
) -> (String, Option<String>) {
    let exif_cs = exif.and_then(color_space_from_exif);
    let icc_profile = extract_icc_profile(path, ext);
    let icc_name = icc_profile.as_deref().and_then(icc_description);
    let color_space = match (&exif_cs, &icc_name) {
        (_, Some(icc)) if icc != "Uncalibrated" => icc.clone(),
        (Some(cs), _) => cs.clone(),
        (None, _) => "Untagged (sRGB assumed)".into(),
    };
    (color_space, icc_name)
}

// ---------------------------------------------------------------------------------------------
// FFmpeg single-frame RGBA pipe
// ---------------------------------------------------------------------------------------------

/// Decode one frame (first frame / cover image) through `ffmpeg-sidecar` into RGBA stdout.
///
/// FFmpeg auto-rotates according to the container's display matrix, so no EXIF transform
/// is applied after this call; the EXIF orientation is still recorded in `ImageMeta`.
fn ffmpeg_single_frame(path: &Path, max_edge: Option<u32>) -> DecodeResult<RgbaImage> {
    wait_for_ffmpeg(Duration::from_secs(90))?;

    let mut cmd = FfmpegCommand::new();
    cmd.args(["-hide_banner", "-nostdin", "-i"]).arg(path);
    cmd.args(["-frames:v", "1", "-an", "-sn", "-dn"]);
    if let Some(edge) = max_edge {
        let vf = format!(
            "scale='min({edge},iw)':'min({edge},ih)':force_original_aspect_ratio=decrease"
        );
        cmd.args(["-vf", &vf]);
    }
    cmd.args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);

    let mut child = cmd
        .spawn()
        .map_err(|e| DecodeError::Ffmpeg(format!("Could not start FFmpeg: {e}")))?;
    let iter = child
        .iter()
        .map_err(|e| DecodeError::Ffmpeg(format!("FFmpeg iterator failed: {e}")))?;

    let mut frame = None;
    let mut errors: Vec<String> = Vec::new();
    for event in iter {
        match event {
            FfmpegEvent::OutputFrame(f) => {
                frame = Some(f);
                break;
            }
            FfmpegEvent::Log(LogLevel::Error | LogLevel::Fatal, msg) => errors.push(msg),
            FfmpegEvent::Error(msg) => errors.push(msg),
            _ => {}
        }
    }
    let _ = child.wait();

    let frame = frame.ok_or_else(|| {
        let detail = errors.join(" ").trim().to_string();
        if detail.is_empty() {
            DecodeError::Ffmpeg(format!(
                "FFmpeg did not return a frame for {}",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("this file")
            ))
        } else {
            DecodeError::Ffmpeg(detail)
        }
    })?;

    let expected = frame.width as usize * frame.height as usize * 4;
    if frame.data.len() < expected {
        return Err(DecodeError::Ffmpeg(format!(
            "FFmpeg returned {} bytes, expected {expected}",
            frame.data.len()
        )));
    }
    RgbaImage::from_raw(frame.width, frame.height, frame.data[..expected].to_vec())
        .ok_or_else(|| DecodeError::Ffmpeg("Invalid RGBA frame dimensions".into()))
}

fn decode_sidecar(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    let image = ffmpeg_single_frame(path, None)?;
    let exif = read_exif(path);
    let orientation = exif
        .as_ref()
        .and_then(orientation_from_exif)
        .unwrap_or(1);
    let (color_space, icc_name) = build_color_info(path, ext, exif.as_ref());
    let meta = ImageMeta {
        width: image.width(),
        height: image.height(),
        bit_depth: 8,
        color_model: "RGBA (FFmpeg rawvideo pipe)".into(),
        color_space,
        icc_profile: icc_name,
        format_label: format!("{} · FFmpeg sidecar", format_label(ext)),
        exif_orientation: orientation,
    };
    Ok(DecodedImage {
        image,
        meta,
        animation: None,
    })
}

// ---------------------------------------------------------------------------------------------
// Camera RAW (rawler)
// ---------------------------------------------------------------------------------------------

fn decode_embedded_jpeg(path: &Path) -> Option<RgbaImage> {
    let bytes = std::fs::read(path).ok()?;
    // Collect SOI offsets (FF D8 FF) and prefer the largest decodable span.
    let mut starts: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i + 3 < bytes.len() {
        if bytes[i] == 0xFF && bytes[i + 1] == 0xD8 && bytes[i + 2] == 0xFF {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    // Prefer candidates after the first; the first is usually the outer preview and may be
    // truncated by the RAW container. Try largest candidates by distance to the last EOI.
    let mut ends: Vec<usize> = Vec::new();
    let mut j = bytes.len().saturating_sub(1);
    while j > 1 {
        if bytes[j - 1] == 0xFF && bytes[j] == 0xD9 {
            ends.push(j + 1);
        }
        j -= 1;
    }
    // Try the last few SOIs with the latest EOIs that follow them.
    let mut attempts = 0;
    for &start in starts.iter().rev().take(12) {
        if let Some(&end) = ends.iter().find(|&&e| e > start + 1024) {
            if end > start && end <= bytes.len() {
                if let Ok(img) =
                    image::load_from_memory_with_format(&bytes[start..end], ImageFormat::Jpeg)
                {
                    return Some(img.to_rgba8());
                }
            }
        }
        attempts += 1;
        if attempts >= 12 {
            break;
        }
    }
    // Last resort: try raw image decoders for embedded TIFF previews.
    image::load_from_memory_with_format(&bytes, ImageFormat::Tiff)
        .ok()
        .map(|img| img.to_rgba8())
}

/// Extract an embedded preview from a RAW file using rawler, without demosaicing the sensor.
fn raw_embedded_image(path: &Path, prefer_small: bool) -> DecodeResult<DynamicImage> {
    let rawfile = RawSource::new(path).map_err(|e| DecodeError::Io(e.to_string()))?;
    let decoder = rawler::get_decoder(&rawfile)
        .map_err(|e| DecodeError::Decode(format!("rawler: {e}")))?;
    let params = RawDecodeParams::default();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut found: Option<DynamicImage> = None;
        if prefer_small {
            if let Ok(Some(thumb)) = decoder.thumbnail_image(&rawfile, &params) {
                found = Some(thumb);
            }
        }
        if found.is_none() {
            if let Ok(Some(preview)) = decoder.preview_image(&rawfile, &params) {
                found = Some(preview);
            }
        }
        if found.is_none() {
            if let Ok(Some(full)) = decoder.full_image(&rawfile, &params) {
                found = Some(full);
            }
        }
        found
    }));
    match result {
        Ok(Some(img)) => Ok(img),
        _ => decode_embedded_jpeg(path)
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| {
                DecodeError::Decode("No embedded RAW preview could be read.".into())
            }),
    }
}

fn decode_raw_full(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    let exif = read_exif(path);
    let exif_ori = exif.as_ref().and_then(orientation_from_exif);
    let (color_space, icc_name) = build_color_info(path, ext, exif.as_ref());
    let label = format_label(ext);

    // Try the full sensor pipeline first: decode CFA data and develop it with rawler.
    let developed = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let rawfile = RawSource::new(path).map_err(|e| DecodeError::Io(e.to_string()))?;
        let decoder = rawler::get_decoder(&rawfile)
            .map_err(|e| DecodeError::Decode(format!("rawler: {e}")))?;
        let params = RawDecodeParams::default();
        let raw = decoder
            .raw_image(&rawfile, &params, false)
            .map_err(|e| DecodeError::Decode(format!("rawler sensor decode: {e}")))?;
        let raw_bps = raw.bps.min(16) as u8;
        let raw_ori = raw.orientation.to_u16() as u8;
        let develop = RawDevelop::default();
        let intermediate = develop
            .develop_intermediate(&raw)
            .map_err(|e| DecodeError::Decode(format!("rawler develop: {e}")))?;
        let dyn_img = intermediate
            .to_dynamic_image()
            .ok_or_else(|| DecodeError::Decode("rawler produced no pixels".into()))?;
        Ok::<_, DecodeError>((dyn_img.to_rgba8(), raw_bps, raw_ori))
    }));

    match developed {
        Ok(Ok((rgba, bits, raw_ori))) => {
            let orientation = exif_ori.unwrap_or(raw_ori);
            let rgba = apply_orientation(&rgba, orientation);
            let meta = ImageMeta {
                width: rgba.width(),
                height: rgba.height(),
                bit_depth: bits,
                color_model: "Bayer/CFA demosaiced to RGB".into(),
                color_space,
                icc_profile: icc_name,
                format_label: format!("{label} · rawler full sensor"),
                exif_orientation: orientation,
            };
            Ok(DecodedImage {
                image: rgba,
                meta,
                animation: None,
            })
        }
        other => {
            // Unsupported camera / not enough sensor metadata: use the embedded JPEG preview so
            // the photo is still viewable.
            let reason = match other {
                Ok(Err(e)) => e.to_string(),
                Err(_) => "rawler panicked on this file".to_string(),
                Ok(Ok(_)) => unreachable!(),
            };
            let preview = raw_embedded_image(path, false)?;
            let rgba = preview.to_rgba8();
            let orientation = exif_ori.unwrap_or(1);
            let rgba = apply_orientation(&rgba, orientation);
            let meta = ImageMeta {
                width: rgba.width(),
                height: rgba.height(),
                bit_depth: 8,
                color_model: "RGB embedded preview".into(),
                color_space,
                icc_profile: icc_name,
                format_label: format!("{label} · embedded preview ({reason})"),
                exif_orientation: orientation,
            };
            Ok(DecodedImage {
                image: rgba,
                meta,
                animation: None,
            })
        }
    }
}

fn decode_raw_thumbnail(path: &Path, ext: &str, max_edge: u32) -> DecodeResult<RgbaImage> {
    let orientation = read_exif_orientation(path).unwrap_or(1);
    let preview = raw_embedded_image(path, true)?;
    let rgba = preview.to_rgba8();
    let oriented = apply_orientation(&rgba, orientation);
    let _ = ext;
    Ok(resize_thumbnail(&oriented, max_edge))
}

// ---------------------------------------------------------------------------------------------
// GIF (gif crate)
// ---------------------------------------------------------------------------------------------

fn gif_disposal(method: gif::DisposalMethod) -> Disposal {
    match method {
        gif::DisposalMethod::Any | gif::DisposalMethod::Keep => Disposal::Keep,
        gif::DisposalMethod::Background => Disposal::Background,
        gif::DisposalMethod::Previous => Disposal::Previous,
    }
}

#[derive(Clone)]
enum PendingDispose {
    None,
    Clear(u32, u32, u32, u32),
    Restore(Box<RgbaImage>),
}

fn clear_region(canvas: &mut RgbaImage, x: u32, y: u32, w: u32, h: u32) {
    let cw = canvas.width();
    let ch = canvas.height();
    let x_end = x.saturating_add(w).min(cw);
    let y_end = y.saturating_add(h).min(ch);
    let stride = cw as usize * 4;
    let raw = canvas.as_mut();
    for py in y.min(ch)..y_end {
        let row = py as usize * stride;
        for px in x.min(cw)..x_end {
            let idx = row + px as usize * 4;
            raw[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        }
    }
}

fn decode_gif(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    options.check_frame_consistency(false);
    options.allow_unknown_blocks(true);
    let file = File::open(path)?;
    let mut decoder = options
        .read_info(BufReader::new(file))
        .map_err(|e| DecodeError::Decode(format!("GIF header: {e}")))?;
    let width = decoder.width() as u32;
    let height = decoder.height() as u32;
    if width == 0 || height == 0 {
        return Err(DecodeError::Decode("GIF has zero dimensions".into()));
    }
    if width as u64 * height as u64 > MAX_CANVAS_PIXELS {
        return Err(DecodeError::Decode("GIF canvas is too large".into()));
    }
    let loop_count = match decoder.repeat() {
        gif::Repeat::Infinite => None,
        gif::Repeat::Finite(0) => Some(1), // no NETSCAPE extension => play once
        gif::Repeat::Finite(n) => Some(n as u32 + 1),
    };

    let mut canvas = RgbaImage::new(width, height);
    let mut frames: Vec<AnimFrame> = Vec::new();
    let mut pending = PendingDispose::None;

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| DecodeError::Decode(format!("GIF frame: {e}")))?
    {
        // Dispose the previous frame.
        match std::mem::replace(&mut pending, PendingDispose::None) {
            PendingDispose::None => {}
            PendingDispose::Clear(x, y, w, h) => clear_region(&mut canvas, x, y, w, h),
            PendingDispose::Restore(saved) => canvas = *saved,
        }

        let fw = frame.width as u32;
        let fh = frame.height as u32;
        let left = frame.left as u32;
        let top = frame.top as u32;
        let disposal = gif_disposal(frame.dispose);
        let saved = if disposal == Disposal::Previous {
            Some(Box::new(canvas.clone()))
        } else {
            None
        };

        let buffer = frame.buffer.as_ref();
        if buffer.len() >= (fw as usize * fh as usize * 4) {
            let cw = width as i64;
            let ch = height as i64;
            let raw = canvas.as_mut();
            let stride = width as usize * 4;
            for fy in 0..fh {
                let dy = top as i64 + fy as i64;
                if dy < 0 || dy >= ch {
                    continue;
                }
                for fx in 0..fw {
                    let dx = left as i64 + fx as i64;
                    if dx < 0 || dx >= cw {
                        continue;
                    }
                    let si = ((fy * fw + fx) * 4) as usize;
                    let alpha = buffer[si + 3];
                    if alpha == 0 {
                        continue; // transparent GIF pixels leave the canvas untouched
                    }
                    let di = dy as usize * stride + dx as usize * 4;
                    raw[di] = buffer[si];
                    raw[di + 1] = buffer[si + 1];
                    raw[di + 2] = buffer[si + 2];
                    raw[di + 3] = alpha;
                }
            }
        }

        let delay_ms = frame.delay as u32 * 10;
        frames.push(AnimFrame {
            image: canvas.clone(),
            delay_ms,
            disposal,
        });

        pending = match disposal {
            Disposal::Background => PendingDispose::Clear(left, top, fw, fh),
            Disposal::Previous => {
                PendingDispose::Restore(saved.unwrap_or_else(|| Box::new(RgbaImage::new(width, height))))
            }
            _ => PendingDispose::None,
        };
    }

    if frames.is_empty() {
        return Err(DecodeError::Decode("GIF contains no frames".into()));
    }

    let exif = read_exif(path);
    let orientation = exif.as_ref().and_then(orientation_from_exif).unwrap_or(1);
    if orientation != 1 {
        for f in &mut frames {
            f.image = apply_orientation(&f.image, orientation);
        }
    }
    let (color_space, icc_name) = build_color_info(path, ext, exif.as_ref());
    let first = frames[0].image.clone();
    let meta = ImageMeta {
        width: first.width(),
        height: first.height(),
        bit_depth: 8,
        color_model: "Indexed palette → RGBA8".into(),
        color_space,
        icc_profile: icc_name,
        format_label: "GIF · gif crate".into(),
        exif_orientation: orientation,
    };
    let animation = Animation {
        format: "GIF".into(),
        frames,
        loop_count,
    };
    Ok(DecodedImage {
        image: first,
        meta,
        animation: Some(animation),
    })
}

// ---------------------------------------------------------------------------------------------
// APNG (png crate)
// ---------------------------------------------------------------------------------------------

/// Walk PNG chunks and report whether an `acTL` chunk exists.
pub fn png_is_apng(path: &Path) -> bool {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut sig = [0u8; 8];
    if file.read_exact(&mut sig).is_err() || &sig != SIG {
        return false;
    }
    let mut header = [0u8; 8];
    let mut guard = 0usize;
    while file.read_exact(&mut header).is_ok() && guard < 100_000 {
        guard += 1;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as u64;
        let kind = &header[4..8];
        if kind == b"acTL" {
            return true;
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return false;
        }
        // Skip chunk data + CRC.
        use std::io::{Seek, SeekFrom};
        if file.seek(SeekFrom::Current((len + 4) as i64)).is_err() {
            return false;
        }
    }
    false
}

fn apng_disposal(op: png::DisposeOp) -> Disposal {
    match op {
        png::DisposeOp::None => Disposal::Keep,
        png::DisposeOp::Background => Disposal::Background,
        png::DisposeOp::Previous => Disposal::Previous,
    }
}

fn compose_over(dst: &mut [u8], src: [u8; 4]) {
    let sa = src[3] as u32;
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst.copy_from_slice(&src);
        return;
    }
    let da = dst[3] as u32;
    let inv = 255 - sa;
    let out_a = sa * 255 + da * inv; // scaled by 255
    if out_a == 0 {
        dst.copy_from_slice(&[0, 0, 0, 0]);
        return;
    }
    for c in 0..3 {
        let s = src[c] as u32 * sa * 255;
        let d = dst[c] as u32 * da * inv;
        dst[c] = ((s + d) / out_a).min(255) as u8;
    }
    dst[3] = ((out_a + 127) / 255).min(255) as u8;
}

fn apng_pixel_to_rgba(
    color: png::ColorType,
    row: &[u8],
    x: usize,
) -> Option<[u8; 4]> {
    match color {
        png::ColorType::Grayscale => {
            let v = *row.get(x)?;
            Some([v, v, v, 255])
        }
        png::ColorType::Rgb => {
            let i = x * 3;
            Some([*row.get(i)?, *row.get(i + 1)?, *row.get(i + 2)?, 255])
        }
        png::ColorType::GrayscaleAlpha => {
            let i = x * 2;
            let v = *row.get(i)?;
            let a = *row.get(i + 1)?;
            Some([v, v, v, a])
        }
        png::ColorType::Rgba => {
            let i = x * 4;
            Some([
                *row.get(i)?,
                *row.get(i + 1)?,
                *row.get(i + 2)?,
                *row.get(i + 3)?,
            ])
        }
        png::ColorType::Indexed => None,
    }
}

/// Decode an APNG with the `png` crate. Sub-frames are composited according to
/// `blend_op` and each frame's `dispose_op` is preserved on the output frame.
fn decode_apng(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    let file = File::open(path)?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| DecodeError::Decode(format!("APNG header: {e}")))?;
    let info = reader.info();
    let width = info.width;
    let height = info.height;
    let actl = info
        .animation_control()
        .copied()
        .ok_or_else(|| DecodeError::Decode("PNG has no acTL chunk".into()))?;
    if width == 0 || height == 0 || width as u64 * height as u64 > MAX_CANVAS_PIXELS {
        return Err(DecodeError::Decode("APNG canvas size is not supported".into()));
    }
    let expected_frames = actl.num_frames as usize;
    if expected_frames == 0 {
        return Err(DecodeError::Decode("APNG declares zero frames".into()));
    }
    let (out_color, out_depth) = reader.output_color_type();
    if out_depth != png::BitDepth::Eight || out_color == png::ColorType::Indexed {
        return Err(DecodeError::Decode(format!(
            "APNG output format {out_color:?}/{out_depth:?} is not supported"
        )));
    }
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| DecodeError::Decode("APNG frame buffer is too large".into()))?;
    let mut raw = vec![0u8; buffer_size];

    let mut canvas = RgbaImage::new(width, height);
    let mut frames: Vec<AnimFrame> = Vec::new();
    let mut pending = PendingDispose::None;
    let mut calls = 0usize;
    let max_calls = expected_frames + 2;

    while frames.len() < expected_frames && calls < max_calls {
        calls += 1;
        let out = reader
            .next_frame(&mut raw)
            .map_err(|e| DecodeError::Decode(format!("APNG frame {}: {e}", frames.len() + 1)))?;
        let fc = match reader.info().frame_control().copied() {
            Some(fc) => fc,
            None => continue, // default image is only a fallback thumbnail, not animated
        };

        // Dispose the previous animation frame.
        match std::mem::replace(&mut pending, PendingDispose::None) {
            PendingDispose::None => {}
            PendingDispose::Clear(x, y, w, h) => clear_region(&mut canvas, x, y, w, h),
            PendingDispose::Restore(saved) => canvas = *saved,
        }

        let disposal = apng_disposal(fc.dispose_op);
        let saved = if disposal == Disposal::Previous {
            Some(Box::new(canvas.clone()))
        } else {
            None
        };

        let fw = out.width as usize;
        let fh = out.height as usize;
        let line_size = out.line_size;
        let px_x = fc.x_offset;
        let px_y = fc.y_offset;
        let cw = width as usize;
        let ch = height as usize;
        let canvas_stride = cw * 4;
        for y in 0..fh {
            let row_start = y * line_size;
            let dy = px_y as usize + y;
            if dy >= ch || row_start >= raw.len() {
                continue;
            }
            let row = &raw[row_start..(row_start + line_size).min(raw.len())];
            for x in 0..fw {
                let dx = px_x as usize + x;
                if dx >= cw {
                    continue;
                }
                let Some(px) = apng_pixel_to_rgba(out.color_type, row, x) else {
                    continue;
                };
                let di = dy * canvas_stride + dx * 4;
                match fc.blend_op {
                    png::BlendOp::Source => {
                        canvas.as_mut()[di..di + 4].copy_from_slice(&px);
                    }
                    png::BlendOp::Over => {
                        compose_over(&mut canvas.as_mut()[di..di + 4], px);
                    }
                }
            }
        }

        let denom = if fc.delay_den == 0 {
            100u32
        } else {
            fc.delay_den as u32
        };
        let delay_ms = ((fc.delay_num as u32 * 1000) + denom / 2) / denom;
        frames.push(AnimFrame {
            image: canvas.clone(),
            delay_ms,
            disposal,
        });

        pending = match disposal {
            Disposal::Background => PendingDispose::Clear(fc.x_offset, fc.y_offset, fc.width, fc.height),
            Disposal::Previous => PendingDispose::Restore(
                saved.unwrap_or_else(|| Box::new(RgbaImage::new(width, height))),
            ),
            _ => PendingDispose::None,
        };
    }

    if frames.is_empty() {
        return Err(DecodeError::Decode("APNG contains no animation frames".into()));
    }

    let exif = read_exif(path);
    let orientation = exif.as_ref().and_then(orientation_from_exif).unwrap_or(1);
    if orientation != 1 {
        for f in &mut frames {
            f.image = apply_orientation(&f.image, orientation);
        }
    }
    let (color_space, icc_name) = build_color_info(path, ext, exif.as_ref());
    let first = frames[0].image.clone();
    let meta = ImageMeta {
        width: first.width(),
        height: first.height(),
        bit_depth: 8,
        color_model: "RGBA8 (APNG composited)".into(),
        color_space,
        icc_profile: icc_name,
        format_label: "APNG · png crate".into(),
        exif_orientation: orientation,
    };
    let animation = Animation {
        format: "APNG".into(),
        frames,
        loop_count: if actl.num_plays == 0 {
            None
        } else {
            Some(actl.num_plays)
        },
    };
    Ok(DecodedImage {
        image: first,
        meta,
        animation: Some(animation),
    })
}

// ---------------------------------------------------------------------------------------------
// WebP animation (image crate, webp feature)
// ---------------------------------------------------------------------------------------------

fn decode_webp(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    use image::AnimationDecoder;
    use image::metadata::LoopCount;

    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let decoder = WebPDecoder::new(reader)
        .map_err(|e| DecodeError::Decode(format!("WebP header: {e}")))?;
    if !decoder.has_animation() {
        drop(decoder);
        return decode_standard(path, ext);
    }
    let loop_count = match decoder.loop_count() {
        LoopCount::Infinite => None,
        LoopCount::Finite(n) => Some(n.get()),
    };
    let raw_frames = decoder
        .into_frames()
        .collect_frames()
        .map_err(|e| DecodeError::Decode(format!("WebP animation: {e}")))?;
    if raw_frames.is_empty() {
        return Err(DecodeError::Decode("WebP contains no frames".into()));
    }
    let mut frames: Vec<AnimFrame> = Vec::with_capacity(raw_frames.len());
    for frame in raw_frames {
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms: u64 = if den == 0 {
            num as u64
        } else {
            (num as u64 + den as u64 / 2) / den as u64
        };
        frames.push(AnimFrame {
            image: frame.into_buffer(),
            delay_ms: delay_ms.min(u32::MAX as u64) as u32,
            // The image-webp decoder hands back fully composited frames; disposal is already
            // resolved internally, so the canvas is kept as-is between frames.
            disposal: Disposal::Keep,
        });
    }
    let exif = read_exif(path);
    let orientation = exif.as_ref().and_then(orientation_from_exif).unwrap_or(1);
    if orientation != 1 {
        for f in &mut frames {
            f.image = apply_orientation(&f.image, orientation);
        }
    }
    let (color_space, icc_name) = build_color_info(path, ext, exif.as_ref());
    let first = frames[0].image.clone();
    let meta = ImageMeta {
        width: first.width(),
        height: first.height(),
        bit_depth: 8,
        color_model: "RGBA8 (WebP animation)".into(),
        color_space,
        icc_profile: icc_name,
        format_label: "Animated WebP".into(),
        exif_orientation: orientation,
    };
    let animation = Animation {
        format: "WebP".into(),
        frames,
        loop_count,
    };
    Ok(DecodedImage {
        image: first,
        meta,
        animation: Some(animation),
    })
}

// ---------------------------------------------------------------------------------------------
// Standard stills (image crate)
// ---------------------------------------------------------------------------------------------

fn describe_color(color: image::ColorType) -> (u8, String) {
    use image::ColorType as C;
    match color {
        C::L8 => (8, "Grayscale 8-bit".into()),
        C::La8 => (8, "Gray + alpha 8-bit".into()),
        C::Rgb8 => (8, "RGB 8-bit".into()),
        C::Rgba8 => (8, "RGBA 8-bit".into()),
        C::L16 => (16, "Grayscale 16-bit".into()),
        C::La16 => (16, "Gray + alpha 16-bit".into()),
        C::Rgb16 => (16, "RGB 16-bit".into()),
        C::Rgba16 => (16, "RGBA 16-bit".into()),
        C::Rgb32F => (32, "RGB 32-bit float".into()),
        C::Rgba32F => (32, "RGBA 32-bit float".into()),
        _ => (8, format!("{color:?}")),
    }
}

fn decode_standard(path: &Path, ext: &str) -> DecodeResult<DecodedImage> {
    let exif = read_exif(path);
    let orientation = exif.as_ref().and_then(orientation_from_exif).unwrap_or(1);
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let guessed = reader.format();
    let decoded: DynamicImage = reader.decode()?;
    let (bits, model) = describe_color(decoded.color());
    let icc_info = build_color_info(path, ext, exif.as_ref());
    let oriented = if orientation == 1 {
        decoded.to_rgba8()
    } else {
        apply_orientation(&decoded.to_rgba8(), orientation)
    };
    let label = match guessed {
        Some(ImageFormat::Jpeg) => "JPEG".to_string(),
        Some(ImageFormat::Png) => {
            if png_is_apng(path) {
                "PNG (APNG)".into()
            } else {
                "PNG".into()
            }
        }
        Some(fmt) => format_label(ext).to_string().pipe_or(fmt),
        None => format_label(ext),
    };
    let meta = ImageMeta {
        width: oriented.width(),
        height: oriented.height(),
        bit_depth: bits,
        color_model: model,
        color_space: icc_info.0,
        icc_profile: icc_info.1,
        format_label: label,
        exif_orientation: orientation,
    };
    Ok(DecodedImage {
        image: oriented,
        meta,
        animation: None,
    })
}

/// Tiny helper to keep format labels tidy without another dependency.
trait PipeOr {
    fn pipe_or(self, fmt: ImageFormat) -> String;
}
impl PipeOr for String {
    fn pipe_or(self, fmt: ImageFormat) -> String {
        if self.is_empty() || self == "IMAGE" {
            format!("{fmt:?}").to_ascii_uppercase()
        } else {
            self
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Public decode entry points
// ---------------------------------------------------------------------------------------------

/// Decode a still or animation at full resolution, with EXIF auto-orientation applied.
pub fn decode_image(path: &Path) -> DecodeResult<DecodedImage> {
    let ext = extension_lower(path);
    if ext.is_empty() {
        return Err(DecodeError::Unsupported("File has no extension".into()));
    }
    if is_raw_extension(&ext) {
        return decode_raw_full(path, &ext);
    }
    if is_sidecar_extension(&ext) {
        return decode_sidecar(path, &ext);
    }
    match ext.as_str() {
        "gif" => return decode_gif(path, &ext),
        "apng" => return decode_apng(path, &ext).or_else(|_| decode_standard(path, &ext)),
        "png" => {
            if png_is_apng(path) {
                match decode_apng(path, &ext) {
                    Ok(img) => return Ok(img),
                    Err(_) => return decode_standard(path, &ext),
                }
            }
            return decode_standard(path, &ext);
        }
        "webp" => return decode_webp(path, &ext),
        _ => {}
    }
    if is_standard_extension(&ext) {
        decode_standard(path, &ext)
    } else {
        // Unknown extension: try the image crate by content before giving up.
        decode_standard(path, &ext)
            .map_err(|e| DecodeError::Unsupported(format!("{ext} ({e})")))
    }
}

/// Resize an RGBA image so its longest edge is at most `max_edge`, preserving aspect ratio.
pub fn resize_thumbnail(src: &RgbaImage, max_edge: u32) -> RgbaImage {
    let (w, h) = (src.width(), src.height());
    let longest = w.max(h);
    if longest <= max_edge || longest == 0 {
        return src.clone();
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    image::imageops::resize(src, nw, nh, FilterType::Triangle)
}

/// High quality downscale used for the interactive viewer preview texture.
pub fn resize_for_display(src: &RgbaImage, max_edge: u32) -> RgbaImage {
    let (w, h) = (src.width(), src.height());
    let longest = w.max(h);
    if longest <= max_edge || longest == 0 {
        return src.clone();
    }
    let scale = max_edge as f32 / longest as f32;
    let nw = ((w as f32 * scale).round() as u32).max(1);
    let nh = ((h as f32 * scale).round() as u32).max(1);
    image::imageops::resize(src, nw, nh, FilterType::Lanczos3)
}

/// Decode a small, orientation-corrected thumbnail.
///
/// RAW files use their embedded previews, next-gen stills are scaled by FFmpeg before
/// they reach Rust, and everything else is decoded by the fastest path available.
pub fn decode_thumbnail(path: &Path, max_edge: u32) -> DecodeResult<RgbaImage> {
    let ext = extension_lower(path);
    if ext.is_empty() {
        return Err(DecodeError::Unsupported("File has no extension".into()));
    }
    if is_raw_extension(&ext) {
        return decode_raw_thumbnail(path, &ext, max_edge);
    }
    if is_sidecar_extension(&ext) {
        // Let FFmpeg downscale while decoding so huge HEIC/AVIF files stay fast.
        let scale_edge = max_edge.max(256).min(1024);
        let frame = ffmpeg_single_frame(path, Some(scale_edge))?;
        return Ok(resize_thumbnail(&frame, max_edge));
    }
    // GIF / APNG / WebP stills: the standard decoder returns the first frame.
    if ext == "gif" {
        // The gif crate may need less memory than a generic image decode for screenshots.
        let orientation = read_exif_orientation(path).unwrap_or(1);
        let mut options = gif::DecodeOptions::new();
        options.set_color_output(gif::ColorOutput::RGBA);
        let file = File::open(path)?;
        let mut decoder = options
            .read_info(BufReader::new(file))
            .map_err(|e| DecodeError::Decode(format!("GIF header: {e}")))?;
        let (w, h) = (decoder.width() as u32, decoder.height() as u32);
        let frame = decoder
            .read_next_frame()
            .map_err(|e| DecodeError::Decode(format!("GIF frame: {e}")))?
            .ok_or_else(|| DecodeError::Decode("GIF contains no frames".into()))?;
        let fw = frame.width as u32;
        let fh = frame.height as u32;
        let left = frame.left as u32;
        let top = frame.top as u32;
        let mut canvas = RgbaImage::new(w, h);
        let buf = frame.buffer.as_ref();
        if buf.len() >= fw as usize * fh as usize * 4 {
            for fy in 0..fh {
                for fx in 0..fw {
                    let si = ((fy * fw + fx) * 4) as usize;
                    if buf[si + 3] == 0 {
                        continue;
                    }
                    let dx = left + fx;
                    let dy = top + fy;
                    if dx < w && dy < h {
                        canvas.put_pixel(
                            dx,
                            dy,
                            Rgba([buf[si], buf[si + 1], buf[si + 2], buf[si + 3]]),
                        );
                    }
                }
            }
        }
        let oriented = apply_orientation(&canvas, orientation);
        return Ok(resize_thumbnail(&oriented, max_edge));
    }

    let orientation = read_exif_orientation(path).unwrap_or(1);
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let decoded = reader.decode()?;
    let rgba = decoded.to_rgba8();
    let oriented = apply_orientation(&rgba, orientation);
    Ok(resize_thumbnail(&oriented, max_edge))
}

// ---------------------------------------------------------------------------------------------
// Export (PNG / JPG / WebP)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Png,
    Jpg,
    Webp,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpg => "jpg",
            Self::Webp => "webp",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpg => "JPG",
            Self::Webp => "WebP",
        }
    }

    pub fn filter_name(self) -> &'static str {
        match self {
            Self::Png => "PNG image",
            Self::Jpg => "JPEG image",
            Self::Webp => "WebP image",
        }
    }
}

fn flatten_for_jpeg(src: &RgbaImage) -> image::RgbImage {
    let mut out = image::RgbImage::new(src.width(), src.height());
    for (dst, px) in out.pixels_mut().zip(src.pixels()) {
        let a = px[3] as u32;
        let inv = 255 - a;
        *dst = image::Rgb([
            ((px[0] as u32 * a + 255 * inv + 127) / 255) as u8,
            ((px[1] as u32 * a + 255 * inv + 127) / 255) as u8,
            ((px[2] as u32 * a + 255 * inv + 127) / 255) as u8,
        ]);
    }
    out
}

/// Encode an RGBA image to PNG, JPG (with quality) or lossless WebP.
pub fn encode_image_file(
    image: &RgbaImage,
    path: &Path,
    format: ExportFormat,
    quality: u8,
) -> DecodeResult<()> {
    let file = File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    let (w, h) = (image.width(), image.height());
    match format {
        ExportFormat::Png => {
            PngEncoder::new(&mut writer)
                .write_image(image.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|e| DecodeError::Decode(format!("PNG encode: {e}")))?;
        }
        ExportFormat::Jpg => {
            let rgb = flatten_for_jpeg(image);
            JpegEncoder::new_with_quality(&mut writer, quality.clamp(1, 100))
                .encode_image(&rgb)
                .map_err(|e| DecodeError::Decode(format!("JPEG encode: {e}")))?;
        }
        ExportFormat::Webp => {
            // The pure-Rust image-webp encoder is lossless.
            WebPEncoder::new_lossless(&mut writer)
                .write_image(image.as_raw(), w, h, ExtendedColorType::Rgba8)
                .map_err(|e| DecodeError::Decode(format!("WebP encode: {e}")))?;
        }
    }
    use std::io::Write;
    writer
        .flush()
        .map_err(|e| DecodeError::Io(format!("Flush export: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orientation_transforms_all_eight_cases() {
        // 2x3 source: pixels are 0..5, stored as [0 1; 2 3; 4 5].
        let mut src = RgbaImage::new(2, 3);
        for (i, px) in src.pixels_mut().enumerate() {
            *px = Rgba([i as u8, i as u8, i as u8, 255]);
        }
        let vals = |img: &RgbaImage| -> Vec<u8> {
            img.pixels().map(|p| p[0]).collect()
        };
        assert_eq!(vals(&apply_orientation(&src, 1)), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(vals(&apply_orientation(&src, 2)), vec![1, 0, 3, 2, 5, 4]);
        assert_eq!(vals(&apply_orientation(&src, 3)), vec![5, 4, 3, 2, 1, 0]);
        assert_eq!(vals(&apply_orientation(&src, 4)), vec![4, 5, 2, 3, 0, 1]);
        // Transposed: 3x2 -> [0 2 4; 1 3 5]
        assert_eq!(vals(&apply_orientation(&src, 5)), vec![0, 2, 4, 1, 3, 5]);
        // 90° clockwise: [4 2 0; 5 3 1]
        assert_eq!(vals(&apply_orientation(&src, 6)), vec![4, 2, 0, 5, 3, 1]);
        // Transverse: [5 3 1; 4 2 0]
        assert_eq!(vals(&apply_orientation(&src, 7)), vec![5, 3, 1, 4, 2, 0]);
        // 90° counter-clockwise: [1 3 5; 0 2 4]
        assert_eq!(vals(&apply_orientation(&src, 8)), vec![1, 3, 5, 0, 2, 4]);
        assert_eq!(apply_orientation(&src, 6).dimensions(), (3, 2));
    }

    #[test]
    fn orientation_roundtrip_is_lossless() {
        let mut src = RgbaImage::new(7, 5);
        for (x, y, px) in src.enumerate_pixels_mut() {
            *px = Rgba([(x * 31) as u8, (y * 47) as u8, (x ^ y) as u8, 200]);
        }
        for orientation in 2..=8u8 {
            let rotated = apply_orientation(&src, orientation);
            // All orientation transforms are involutions except 3, 6 and 8.
            let inverse = match orientation {
                3 => 3,
                6 => 8,
                8 => 6,
                other => other,
            };
            let back = apply_orientation(&rotated, inverse);
            assert_eq!(src, back, "orientation {orientation} did not round-trip");
        }
    }

    #[test]
    fn jpeg_exif_orientation_is_applied_automatically() {
        let src = RgbaImage::from_fn(8, 4, |x, _| {
            if x < 4 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let mut jpeg = Vec::new();
        DynamicImage::ImageRgba8(src)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        // Minimal APP1 EXIF block: big-endian TIFF header + IFD0 with Orientation = 6.
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"MM");
        tiff.extend_from_slice(&42u16.to_be_bytes());
        tiff.extend_from_slice(&8u32.to_be_bytes());
        tiff.extend_from_slice(&1u16.to_be_bytes());
        tiff.extend_from_slice(&0x0112u16.to_be_bytes());
        tiff.extend_from_slice(&3u16.to_be_bytes());
        tiff.extend_from_slice(&1u32.to_be_bytes());
        tiff.extend_from_slice(&[0, 6, 0, 0]);
        tiff.extend_from_slice(&0u32.to_be_bytes());
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let mut segment = vec![0xFF, 0xE1];
        segment.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        segment.extend_from_slice(&payload);
        let mut with_exif = vec![jpeg[0], jpeg[1]];
        with_exif.extend_from_slice(&segment);
        with_exif.extend_from_slice(&jpeg[2..]);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oriented.jpg");
        std::fs::write(&path, &with_exif).unwrap();
        assert_eq!(read_exif_orientation(&path), Some(6));
        let decoded = decode_image(&path).unwrap();
        assert_eq!(decoded.meta.exif_orientation, 6);
        assert_eq!(decoded.image.dimensions(), (4, 8));
        // Orientation 6 rotates 90 degrees clockwise: the stored left (red) half becomes the top.
        assert!(decoded.image.get_pixel(0, 0)[0] > 180, "top-left should be red");
        assert!(decoded.image.get_pixel(0, 7)[2] > 180, "bottom-left should be blue");
    }

    #[test]
    fn rejects_tiny_invalid_inputs_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.png");
        std::fs::write(&path, b"not an image").unwrap();
        assert!(decode_image(&path).is_err());
        assert!(decode_thumbnail(&path, 256).is_err());
    }
}

