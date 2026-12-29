//! Windows Photos style gallery, immersive viewer, editing controls and Live Photo UI.
//!
//! The module owns:
//! * folder scanning and Live Photo / Motion Photo grouping,
//! * a rayon powered thumbnail pipeline with an LRU memory cache and a disk cache,
//! * the light gallery grid, the dark viewer with zoom-to-cursor / pan / filmstrip,
//! * non-destructive quick edits (rotate, flip, crop, exposure, contrast) and export,
//! * animated playback controls and the hover/hold LIVE pill overlay.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::collections::hash_map::DefaultHasher;
use std::io::{BufReader, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use egui::{
    pos2, Align, Align2, Color32, ColorImage, CornerRadius, CursorIcon, FontData, FontDefinitions,
    FontFamily, FontId, Frame, Layout, Margin, PointerButton, Pos2, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, Vec2,
};
use image::RgbaImage;
use rayon::prelude::*;

use crate::decoder::{
    self, Animation, DecodeError, DecodedImage, ExportFormat, FfmpegStatus, ImageMeta,
};
use crate::inspector::{self, AnimationInfo, InspectorData};
use crate::live_photo::{self, LivePhoto, LivePlayer, LiveSource, VIDEO_EXTENSIONS};

// ---------------------------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------------------------

const GALLERY_BG: Color32 = Color32::from_rgb(245, 245, 247);
const CARD_WHITE: Color32 = Color32::from_rgb(255, 255, 255);
const GALLERY_BORDER: Color32 = Color32::from_rgb(226, 228, 234);
const TEXT_DARK: Color32 = Color32::from_rgb(26, 27, 31);
const TEXT_SUBTLE: Color32 = Color32::from_rgb(98, 103, 115);
const ACCENT: Color32 = Color32::from_rgb(0, 103, 192);
const VIEWER_BG: Color32 = Color32::from_rgb(12, 13, 16);
const TOPBAR_BG: Color32 = Color32::from_rgb(17, 18, 23);
const CARD_DARK: Color32 = Color32::from_rgb(24, 25, 31);
const CARD_DARK_2: Color32 = Color32::from_rgb(31, 33, 41);
const BORDER_DARK: Color32 = Color32::from_rgb(48, 51, 62);
const TEXT_LIGHT: Color32 = Color32::from_rgb(238, 240, 245);
const TEXT_MUTED: Color32 = Color32::from_rgb(152, 158, 172);
const ACCENT_LIGHT: Color32 = Color32::from_rgb(96, 196, 255);
const LIVE_RED: Color32 = Color32::from_rgb(255, 84, 112);
const WARN_AMBER: Color32 = Color32::from_rgb(255, 196, 92);
const BAD_RED: Color32 = Color32::from_rgb(255, 128, 128);

const THUMB_EDGE: u32 = 384;
/// Maximum decoded thumbnails kept in RAM (~94 MB at the worst case for 384 px RGBA).
const THUMB_MEM_CAP: usize = 160;
/// Maximum thumbnail textures kept on the GPU; off-screen ones are evicted and reloaded lazily.
const THUMB_TEX_CAP: usize = 260;
const THUMB_DISK_MAX_BYTES: u64 = 192 * 1024 * 1024;
const THUMB_DISK_MAX_FILES: usize = 3000;
const THUMB_DISK_KEEP_BYTES: u64 = 132 * 1024 * 1024;
const THUMB_DISK_KEEP_FILES: usize = 2000;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 24.0;

// ---------------------------------------------------------------------------------------------
// UI theme helpers
// ---------------------------------------------------------------------------------------------

/// Install Windows fonts when available and the light gallery theme.
pub fn configure_egui(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let font_dir = Path::new(&windir).join("Fonts");
    for (file, family, name) in [
        ("segoeui.ttf", FontFamily::Proportional, "Segoe UI"),
        ("consola.ttf", FontFamily::Monospace, "Consolas"),
    ] {
        let path = font_dir.join(file);
        if let Ok(bytes) = fs::read(&path) {
            fonts
                .font_data
                .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
            fonts
                .families
                .entry(family)
                .or_default()
                .insert(0, name.to_owned());
        }
    }
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::ThemePreference::Light);
    let mut v = egui::Visuals::light();
    v.panel_fill = GALLERY_BG;
    v.window_fill = CARD_WHITE;
    v.window_stroke = Stroke::new(1.0_f32, GALLERY_BORDER);
    v.window_corner_radius = CornerRadius::same(14);
    v.extreme_bg_color = Color32::from_rgb(240, 241, 245);
    v.faint_bg_color = Color32::from_rgb(249, 249, 251);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = Color32::from_rgb(204, 228, 250);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_DARK);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, GALLERY_BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_DARK);
    v.widgets.inactive.bg_fill = CARD_WHITE;
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(240, 241, 245);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(222, 225, 232));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, TEXT_DARK);
    v.widgets.hovered.bg_fill = CARD_WHITE;
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(232, 238, 247);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(186, 204, 226));
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, TEXT_DARK);
    v.widgets.active.bg_fill = Color32::from_rgb(224, 234, 246);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(220, 232, 247);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, TEXT_DARK);
    v.widgets.open.bg_fill = CARD_WHITE;
    v.widgets.open.weak_bg_fill = Color32::from_rgb(236, 242, 250);
    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = Vec2::new(8.0, 8.0);
        s.spacing.button_padding = Vec2::new(12.0, 6.0);
        s.spacing.scroll.bar_width = 10.0;
        s.spacing.scroll.floating = false;
    });
}

/// Apply dark widget colours to a sub-UI so standard widgets stay readable on dark panels.
fn apply_dark_visuals(ui: &mut Ui) {
    let v = ui.visuals_mut();
    v.dark_mode = true;
    v.override_text_color = Some(TEXT_LIGHT);
    v.panel_fill = TOPBAR_BG;
    v.window_fill = CARD_DARK;
    v.extreme_bg_color = Color32::from_rgb(11, 12, 15);
    v.faint_bg_color = Color32::from_rgb(22, 23, 29);
    v.hyperlink_color = ACCENT_LIGHT;
    v.selection.bg_fill = Color32::from_rgb(32, 82, 128);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_LIGHT);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_LIGHT);
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_DARK);
    v.widgets.noninteractive.bg_fill = CARD_DARK;
    v.widgets.noninteractive.weak_bg_fill = CARD_DARK;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(222, 226, 235));
    v.widgets.inactive.bg_fill = Color32::from_rgb(36, 38, 48);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(32, 34, 43);
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_DARK);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.bg_fill = Color32::from_rgb(48, 52, 66);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(44, 48, 61);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(86, 92, 110));
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.bg_fill = Color32::from_rgb(28, 74, 116);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(28, 74, 116);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT_LIGHT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.open.bg_fill = Color32::from_rgb(40, 43, 54);
    v.widgets.open.weak_bg_fill = Color32::from_rgb(40, 43, 54);
}

// ---------------------------------------------------------------------------------------------
// Small formatting helpers
// ---------------------------------------------------------------------------------------------

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn human_size(bytes: u64) -> String {
    inspector::format_bytes(bytes)
}

fn month_name(m: u32) -> &'static str {
    [
        "January", "February", "March", "April", "May", "June", "July", "August", "September",
        "October", "November", "December",
    ][(m.saturating_sub(1)).min(11) as usize]
}

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn day_number(t: Option<SystemTime>) -> Option<i64> {
    let secs = t?.duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some((secs / 86_400) as i64)
}

fn day_label(day: Option<i64>) -> String {
    let Some(d) = day else {
        return "Unknown date".to_owned();
    };
    let today = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.as_secs() / 86_400) as i64)
        .unwrap_or(0);
    if d == today {
        "Today".to_owned()
    } else if d == today - 1 {
        "Yesterday".to_owned()
    } else {
        let (y, m, day_of_month) = civil_from_days(d);
        format!("{} {}, {}", month_name(m), day_of_month, y)
    }
}

fn file_time_label(t: Option<SystemTime>) -> String {
    let Some(secs) = t.and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()) else {
        return "unknown".to_owned();
    };
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    let rem = secs % 86_400;
    format!(
        "{} {}, {} · {:02}:{:02} UTC",
        month_name(m),
        d,
        y,
        rem / 3600,
        (rem % 3600) / 60
    )
}

fn abs_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn mtime_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn item_badge(ext: &str) -> Option<String> {
    if decoder::is_raw_extension(ext) {
        Some("RAW".to_owned())
    } else if ext == "gif" || ext == "apng" {
        // APNG files usually carry a .png extension and are detected when decoded; only
        // explicit animation extensions are badged here so plain PNGs are never mislabelled.
        Some("ANIM".to_owned())
    } else if decoder::is_sidecar_extension(ext) {
        Some(ext.to_ascii_uppercase())
    } else {
        None
    }
}

fn badge_color(ext: &str) -> Color32 {
    if decoder::is_raw_extension(ext) {
        Color32::from_rgba_unmultiplied(84, 54, 10, 210)
    } else if decoder::is_sidecar_extension(ext) {
        Color32::from_rgba_unmultiplied(20, 64, 104, 210)
    } else {
        Color32::from_rgba_unmultiplied(64, 34, 96, 210)
    }
}

// ---------------------------------------------------------------------------------------------
// Thumbnail cache (LRU memory + disk cache)
// ---------------------------------------------------------------------------------------------

fn thumbnail_cache_dir() -> PathBuf {
    if let Ok(base) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(base).join("LuminaPhotos").join("Thumbnails");
    }
    if let Ok(base) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(base).join("lumina-photos").join("thumbnails");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("lumina-photos")
            .join("thumbnails");
    }
    std::env::temp_dir().join("lumina-photos-thumbnails")
}

fn thumbnail_key(path: &Path, mtime_ns: u128, len: u64) -> u64 {
    let mut h = DefaultHasher::new();
    path.to_string_lossy().hash(&mut h);
    mtime_ns.hash(&mut h);
    len.hash(&mut h);
    THUMB_EDGE.hash(&mut h);
    h.finish()
}

struct ThumbnailCache {
    dir: PathBuf,
    mem: Mutex<lru::LruCache<u64, Arc<RgbaImage>>>,
    writes: AtomicU64,
    temp_seq: AtomicU64,
}

impl ThumbnailCache {
    fn new() -> Self {
        let dir = thumbnail_cache_dir();
        let _ = fs::create_dir_all(&dir);
        let cap = NonZeroUsize::new(THUMB_MEM_CAP).unwrap_or(NonZeroUsize::MIN);
        Self {
            dir,
            mem: Mutex::new(lru::LruCache::new(cap)),
            writes: AtomicU64::new(0),
            temp_seq: AtomicU64::new(0),
        }
    }

    fn mem_get(&self, key: u64) -> Option<Arc<RgbaImage>> {
        let mut guard = self.mem.lock().ok()?;
        guard.get(&key).cloned()
    }

    fn mem_put(&self, key: u64, image: Arc<RgbaImage>) {
        if let Ok(mut guard) = self.mem.lock() {
            guard.put(key, image);
        }
    }

    fn disk_path(&self, key: u64) -> PathBuf {
        self.dir.join(format!("{key:016x}.lum"))
    }

    fn disk_read(&self, key: u64) -> Option<Arc<RgbaImage>> {
        let path = self.disk_path(key);
        let file = fs::File::open(&path).ok()?;
        let mut data = Vec::new();
        if file.metadata().map(|m| m.len() > 64 * 1024 * 1024).unwrap_or(true) {
            let _ = fs::remove_file(&path);
            return None;
        }
        BufReader::new(file).read_to_end(&mut data).ok()?;
        let parsed = Self::parse_disk(&data);
        match parsed {
            Some(img) => {
                // Mark as recently used for the pruning pass.
                if let Ok(handle) = fs::OpenOptions::new().write(true).open(&path) {
                    let _ = handle.set_modified(SystemTime::now());
                }
                Some(Arc::new(img))
            }
            None => {
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    fn parse_disk(data: &[u8]) -> Option<RgbaImage> {
        if data.len() < 16 || &data[0..4] != b"LUMT" {
            return None;
        }
        let w = u32::from_le_bytes(data[4..8].try_into().ok()?);
        let h = u32::from_le_bytes(data[8..12].try_into().ok()?);
        let edge = u32::from_le_bytes(data[12..16].try_into().ok()?);
        if edge != THUMB_EDGE || w == 0 || h == 0 || w > 4096 || h > 4096 {
            return None;
        }
        let expected = 16usize.checked_add((w as usize).checked_mul(h as usize)?.checked_mul(4)?)?;
        if data.len() != expected {
            return None;
        }
        RgbaImage::from_raw(w, h, data[16..].to_vec())
    }

    fn disk_write(&self, key: u64, image: &RgbaImage) {
        if fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            return;
        }
        let mut bytes = Vec::with_capacity(16 + image.as_raw().len());
        bytes.extend_from_slice(b"LUMT");
        bytes.extend_from_slice(&w.to_le_bytes());
        bytes.extend_from_slice(&h.to_le_bytes());
        bytes.extend_from_slice(&THUMB_EDGE.to_le_bytes());
        bytes.extend_from_slice(image.as_raw());
        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = self.dir.join(format!(
            "{key:016x}.{}.{seq}.tmp",
            std::process::id()
        ));
        let final_path = self.disk_path(key);
        if fs::write(&tmp, &bytes).is_ok() {
            // On Windows rename fails if the destination exists; that is fine, the cache entry is valid.
            if fs::rename(&tmp, &final_path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
        let count = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
        if count % 32 == 0 {
            self.prune_disk();
        }
    }

    fn prune_disk(&self) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total: u64 = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("lum") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            total = total.saturating_add(meta.len());
            files.push((
                meta.modified().unwrap_or(UNIX_EPOCH),
                meta.len(),
                path,
            ));
        }
        if total <= THUMB_DISK_MAX_BYTES && files.len() <= THUMB_DISK_MAX_FILES {
            return;
        }
        files.sort_by_key(|(modified, _, _)| *modified);
        let mut remaining = files.len();
        for (_, len, path) in files {
            if total <= THUMB_DISK_KEEP_BYTES && remaining <= THUMB_DISK_KEEP_FILES {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
            remaining = remaining.saturating_sub(1);
        }
    }

    /// Return a cached thumbnail or decode, downscale and cache it.
    fn load_or_decode(
        &self,
        path: &Path,
        mtime_ns: u128,
        len: u64,
    ) -> Result<Arc<RgbaImage>, String> {
        let key = thumbnail_key(path, mtime_ns, len);
        if let Some(mem) = self.mem_get(key) {
            return Ok(mem);
        }
        if let Some(disk) = self.disk_read(key) {
            self.mem_put(key, disk.clone());
            return Ok(disk);
        }
        let thumb = decoder::decode_thumbnail(path, THUMB_EDGE).map_err(|e| e.to_string())?;
        let arc = Arc::new(thumb);
        self.disk_write(key, &arc);
        self.mem_put(key, arc.clone());
        Ok(arc)
    }
}

// ---------------------------------------------------------------------------------------------
// Non-destructive quick edits
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct QuickEdits {
    /// Clockwise quarter turns (0..=3).
    rotation: u8,
    flip_h: bool,
    flip_v: bool,
    /// Crop in normalized coordinates `[x, y, width, height]` relative to the oriented image.
    crop: [f32; 4],
    /// Exposure in stops (`EV`).
    exposure: f32,
    /// Contrast in -1..=1 around mid grey.
    contrast: f32,
}

impl Default for QuickEdits {
    fn default() -> Self {
        Self {
            rotation: 0,
            flip_h: false,
            flip_v: false,
            crop: [0.0, 0.0, 1.0, 1.0],
            exposure: 0.0,
            contrast: 0.0,
        }
    }
}

fn crop_is_full(c: &[f32; 4]) -> bool {
    c[0] <= 1e-4 && c[1] <= 1e-4 && c[2] >= 1.0 - 1e-4 && c[3] >= 1.0 - 1e-4
}

fn sanitize_crop(c: &[f32; 4]) -> [f32; 4] {
    if crop_is_full(c) {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let x = c[0].clamp(0.0, 0.99);
    let y = c[1].clamp(0.0, 0.99);
    let w = c[2].clamp(0.005, 1.0 - x);
    let h = c[3].clamp(0.005, 1.0 - y);
    let out = [x, y, w, h];
    if crop_is_full(&out) {
        [0.0, 0.0, 1.0, 1.0]
    } else {
        out
    }
}

impl QuickEdits {
    fn is_identity(&self) -> bool {
        self.rotation % 4 == 0
            && !self.flip_h
            && !self.flip_v
            && crop_is_full(&self.crop)
            && self.exposure.abs() < 1e-4
            && self.contrast.abs() < 1e-4
    }

    fn has_light(&self) -> bool {
        self.exposure.abs() >= 1e-4 || self.contrast.abs() >= 1e-4
    }


    fn has_crop(&self) -> bool {
        !crop_is_full(&self.crop)
    }
}

fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(v: f32) -> f32 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn build_tone_lut(exposure: f32, contrast: f32) -> [u8; 256] {
    let gain = 2.0_f32.powf(exposure.clamp(-5.0, 5.0));
    let contrast_factor = 1.0 + contrast.clamp(-1.0, 1.0);
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let linear = srgb_to_linear(i as f32 / 255.0);
        let exposed = (linear * gain).clamp(0.0, 1.0);
        let display = linear_to_srgb(exposed);
        let contrasted = ((display - 0.5) * contrast_factor + 0.5).clamp(0.0, 1.0);
        *slot = (contrasted * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// Apply quick edits in a fixed order: rotate -> flip -> crop -> exposure/contrast.
fn apply_edits(src: &RgbaImage, edits: &QuickEdits) -> RgbaImage {
    let mut work: Option<RgbaImage> = None;
    let rot = edits.rotation % 4;
    if rot != 0 {
        let base = work.as_ref().unwrap_or(src);
        let next = match rot {
            1 => image::imageops::rotate90(base),
            2 => image::imageops::rotate180(base),
            _ => image::imageops::rotate270(base),
        };
        work = Some(next);
    }
    if edits.flip_h {
        let base = work.as_ref().unwrap_or(src);
        work = Some(image::imageops::flip_horizontal(base));
    }
    if edits.flip_v {
        let base = work.as_ref().unwrap_or(src);
        work = Some(image::imageops::flip_vertical(base));
    }
    let crop = sanitize_crop(&edits.crop);
    if !crop_is_full(&crop) {
        let base = work.as_ref().unwrap_or(src);
        let (bw, bh) = base.dimensions();
        let x0 = ((crop[0] * bw as f32).floor() as u32).min(bw.saturating_sub(1));
        let y0 = ((crop[1] * bh as f32).floor() as u32).min(bh.saturating_sub(1));
        let x1 = (((crop[0] + crop[2]) * bw as f32).ceil() as u32).clamp(x0 + 1, bw);
        let y1 = (((crop[1] + crop[3]) * bh as f32).ceil() as u32).clamp(y0 + 1, bh);
        work = Some(image::imageops::crop_imm(base, x0, y0, x1 - x0, y1 - y0).to_image());
    }

    if !edits.has_light() {
        return match work {
            Some(img) => img,
            None => src.clone(),
        };
    }

    let mut out = match work {
        Some(img) => img,
        None => src.clone(),
    };
    let lut = build_tone_lut(edits.exposure, edits.contrast);
    for px in out.pixels_mut() {
        px[0] = lut[px[0] as usize];
        px[1] = lut[px[1] as usize];
        px[2] = lut[px[2] as usize];
        // Alpha is intentionally preserved.
    }
    out
}

fn edited_dimensions(w: u32, h: u32, edits: &QuickEdits) -> (u32, u32) {
    let (mut ow, mut oh) = if edits.rotation % 2 == 1 { (h, w) } else { (w, h) };
    let crop = sanitize_crop(&edits.crop);
    if !crop_is_full(&crop) {
        ow = ((ow as f32 * crop[2]).round() as u32).max(1);
        oh = ((oh as f32 * crop[3]).round() as u32).max(1);
    }
    (ow.max(1), oh.max(1))
}

// ---------------------------------------------------------------------------------------------
// App data model
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ThumbState {
    Pending,
    Ready,
    Failed,
}

#[derive(Clone)]
struct MediaItem {
    id: u64,
    path: PathBuf,
    name: String,
    stem: String,
    ext: String,
    size: u64,
    modified: Option<SystemTime>,
    mtime_ns: u128,
    live: Option<LivePhoto>,
    thumb_state: ThumbState,
    thumb_error: Option<String>,
    thumb_tex: Option<TextureHandle>,
}

impl MediaItem {
    fn matches(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.name.to_lowercase().contains(query_lower) || self.ext.contains(query_lower)
    }
}

struct ScannedItem {
    path: PathBuf,
    name: String,
    stem: String,
    ext: String,
    size: u64,
    modified: Option<SystemTime>,
    mtime_ns: u128,
    live: Option<LivePhoto>,
}

struct ScanMsg {
    generation: u64,
    folder: PathBuf,
    result: Result<Vec<ScannedItem>, String>,
    focus: Option<PathBuf>,
}

#[derive(Clone)]
struct ThumbJob {
    id: u64,
    path: PathBuf,
    mtime_ns: u128,
    len: u64,
}

struct ThumbMsg {
    generation: u64,
    id: u64,
    result: Result<Arc<RgbaImage>, String>,
}

enum ViewerMsg {
    /// Fast embedded preview (for RAW files) shown while the full sensor data is developed.
    Preview {
        token: u64,
        item_id: u64,
        preview: RgbaImage,
    },
    Decoded {
        token: u64,
        item_id: u64,
        result: Result<DecodedImage, DecodeError>,
    },
    Inspector {
        token: u64,
        item_id: u64,
        data: Option<InspectorData>,
    },
}

struct ExportMsg {
    path: PathBuf,
    result: Result<(), String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppMode {
    Gallery,
    Viewer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SortMode {
    DateNewest,
    DateOldest,
    NameAsc,
    SizeDesc,
}

impl SortMode {
    const ALL: [SortMode; 4] = [
        SortMode::DateNewest,
        SortMode::DateOldest,
        SortMode::NameAsc,
        SortMode::SizeDesc,
    ];

    fn label(self) -> &'static str {
        match self {
            SortMode::DateNewest => "Date · newest first",
            SortMode::DateOldest => "Date · oldest first",
            SortMode::NameAsc => "Name · A to Z",
            SortMode::SizeDesc => "File size · largest",
        }
    }

    fn grouped_by_day(self) -> bool {
        matches!(self, SortMode::DateNewest | SortMode::DateOldest)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CropDrag {
    Move,
    Left,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

struct InspectorRuntime {
    loading: bool,
    data: Option<InspectorData>,
    error: Option<String>,
}

impl InspectorRuntime {
    fn idle() -> Self {
        Self {
            loading: false,
            data: None,
            error: None,
        }
    }
}

struct Toast {
    text: String,
    error: bool,
    created: Instant,
}

struct ViewerState {
    item_id: Option<u64>,
    loading: bool,
    error: Option<String>,
    full: Option<Arc<RgbaImage>>,
    preview_src: Option<Arc<RgbaImage>>,
    meta: Option<ImageMeta>,
    animation: Option<Animation>,
    // Single texture reused for the still preview / edited preview / animation frame.
    main_tex: Option<TextureHandle>,
    main_tex_size: [u32; 2],
    tex_is_anim: bool,
    tex_edit_rev: u64,
    tex_anim_index: Option<usize>,
    edits_rev: u64,
    edit: QuickEdits,
    show_edit: bool,
    crop_mode: bool,
    crop_before: [f32; 4],
    crop_drag: Option<CropDrag>,
    zoom: f32,
    pan: Vec2,
    anim_playing: bool,
    anim_index: usize,
    anim_elapsed_ms: f64,
    anim_last_tick: Option<Instant>,
    anim_plays_completed: u32,
    live_player: LivePlayer,
    live_tex: Option<TextureHandle>,
    live_tex_seq: u64,
    live_pinned: bool,
    export_open: bool,
}

impl ViewerState {
    fn new(edits: QuickEdits) -> Self {
        Self {
            item_id: None,
            loading: false,
            error: None,
            full: None,
            preview_src: None,
            meta: None,
            animation: None,
            main_tex: None,
            main_tex_size: [1, 1],
            tex_is_anim: false,
            tex_edit_rev: u64::MAX,
            tex_anim_index: None,
            edits_rev: 0,
            edit: edits,
            show_edit: false,
            crop_mode: false,
            crop_before: [0.0, 0.0, 1.0, 1.0],
            crop_drag: None,
            zoom: 1.0,
            pan: Vec2::ZERO,
            anim_playing: false,
            anim_index: 0,
            anim_elapsed_ms: 0.0,
            anim_last_tick: None,
            anim_plays_completed: 0,
            live_player: LivePlayer::new(),
            live_tex: None,
            live_tex_seq: 0,
            live_pinned: false,
            export_open: false,
        }
    }
}

/// Gallery application state.
pub struct GalleryApp {
    mode: AppMode,
    cache: Arc<ThumbnailCache>,
    items: Vec<MediaItem>,
    id_to_index: HashMap<u64, usize>,
    next_id: u64,
    folder: Option<PathBuf>,
    scanning: bool,
    scan_generation: u64,
    scan_tx: Sender<ScanMsg>,
    scan_rx: Receiver<ScanMsg>,
    thumb_tx: Sender<ThumbMsg>,
    thumb_rx: Receiver<ThumbMsg>,
    thumb_generation: u64,
    active_thumb_gen: Arc<AtomicU64>,
    thumb_total: usize,
    thumb_loaded: usize,
    viewer_tx: Sender<ViewerMsg>,
    viewer_rx: Receiver<ViewerMsg>,
    export_tx: Sender<ExportMsg>,
    export_rx: Receiver<ExportMsg>,
    viewer_generation: u64,
    viewer: ViewerState,
    inspector_open: bool,
    inspector: InspectorRuntime,
    edit_map: HashMap<u64, QuickEdits>,
    search: String,
    sort: SortMode,
    filmstrip: Vec<u64>,
    filmstrip_scroll: bool,
    toast: Option<Toast>,
    export_format: ExportFormat,
    export_quality: u8,
    exporting: bool,
    ffmpeg_was_ready: bool,
}

// ---------------------------------------------------------------------------------------------
// Folder scanning (folder pairing and Motion Photo detection)
// ---------------------------------------------------------------------------------------------

fn scan_folder_sync(dir: &Path) -> Result<Vec<ScannedItem>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("Cannot read folder: {e}"))?;
    let mut still_paths: Vec<PathBuf> = Vec::new();
    let mut video_paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let ext = decoder::extension_lower(&path);
        if ext.is_empty() {
            continue;
        }
        if decoder::is_supported_image(&path) {
            still_paths.push(path);
        } else if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
            video_paths.push(path);
        }
    }

    let pairs = live_photo::pair_folder(&still_paths, &video_paths);
    let mut out = Vec::new();
    for path in still_paths {
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        let ext = decoder::extension_lower(&path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "(unknown)".to_owned());
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        let live = match pairs.get(&path) {
            Some(video) => Some(LivePhoto::paired_video(video.clone())),
            None => {
                // Google / Samsung Motion Photos are JPEG files with a trailing MP4.
                if matches!(ext.as_str(), "jpg" | "jpeg") {
                    live_photo::detect_motion_photo(&path)
                } else {
                    None
                }
            }
        };
        out.push(ScannedItem {
            path,
            name,
            stem,
            ext,
            size: meta.len(),
            modified: meta.modified().ok(),
            mtime_ns: mtime_nanos(&meta),
            live,
        });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// GalleryApp: construction and background work
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    /// Build the app. `initial` is an optional folder or file passed on the command line.
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        let (scan_tx, scan_rx) = mpsc::channel();
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (viewer_tx, viewer_rx) = mpsc::channel();
        let (export_tx, export_rx) = mpsc::channel();
        let mut app = Self {
            mode: AppMode::Gallery,
            cache: Arc::new(ThumbnailCache::new()),
            items: Vec::new(),
            id_to_index: HashMap::new(),
            next_id: 1,
            folder: None,
            scanning: false,
            scan_generation: 0,
            scan_tx,
            scan_rx,
            thumb_tx,
            thumb_rx,
            thumb_generation: 0,
            active_thumb_gen: Arc::new(AtomicU64::new(0)),
            thumb_total: 0,
            thumb_loaded: 0,
            viewer_tx,
            viewer_rx,
            export_tx,
            export_rx,
            viewer_generation: 0,
            viewer: ViewerState::new(QuickEdits::default()),
            inspector_open: false,
            inspector: InspectorRuntime::idle(),
            edit_map: HashMap::new(),
            search: String::new(),
            sort: SortMode::DateNewest,
            filmstrip: Vec::new(),
            filmstrip_scroll: false,
            toast: None,
            export_format: ExportFormat::Png,
            export_quality: 92,
            exporting: false,
            ffmpeg_was_ready: false,
        };
        if let Some(path) = initial {
            app.open_path(&cc.egui_ctx, path);
        }
        app
    }

    fn set_toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            error,
            created: Instant::now(),
        });
    }

    fn rebuild_index(&mut self) {
        self.id_to_index.clear();
        for (i, item) in self.items.iter().enumerate() {
            self.id_to_index.insert(item.id, i);
        }
    }

    fn item_cloned(&self, id: u64) -> Option<MediaItem> {
        self.id_to_index.get(&id).and_then(|&i| self.items.get(i)).cloned()
    }

    fn apply_sort(&mut self) {
        match self.sort {
            SortMode::DateNewest => self.items.sort_by(|a, b| {
                b.modified
                    .cmp(&a.modified)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            SortMode::DateOldest => self.items.sort_by(|a, b| {
                a.modified
                    .cmp(&b.modified)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            SortMode::NameAsc => self
                .items
                .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
            SortMode::SizeDesc => self
                .items
                .sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name))),
        }
        self.rebuild_index();
    }

    fn open_path(&mut self, ctx: &egui::Context, path: PathBuf) {
        let path = abs_path(&path);
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => self.start_scan(ctx, path, None),
            Ok(meta) if meta.is_file() => {
                let parent = path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| path.clone());
                self.start_scan(ctx, parent, Some(path));
            }
            _ => self.set_toast(format!("File or folder not found: {}", path.display()), true),
        }
    }

    fn start_scan(&mut self, ctx: &egui::Context, dir: PathBuf, focus: Option<PathBuf>) {
        self.scan_generation += 1;
        let generation = self.scan_generation;
        self.scanning = true;
        self.folder = Some(dir.clone());
        // Invalidate any running thumbnail batch and close the viewer.
        self.thumb_generation += 1;
        self.active_thumb_gen.store(self.thumb_generation + 1000, Ordering::SeqCst);
        self.close_viewer_internal();
        self.items.clear();
        self.id_to_index.clear();
        self.edit_map.clear();
        self.search.clear();
        self.thumb_total = 0;
        self.thumb_loaded = 0;
        self.inspector = InspectorRuntime::idle();
        let tx = self.scan_tx.clone();
        let folder = dir.clone();
        let focus_clone = focus.clone();
        let spawn = std::thread::Builder::new()
            .name("lumina-scan".to_owned())
            .spawn(move || {
                let result = scan_folder_sync(&folder);
                let _ = tx.send(ScanMsg {
                    generation,
                    folder,
                    result,
                    focus: focus_clone,
                });
            });
        if spawn.is_err() {
            self.scanning = false;
            self.set_toast("Could not start the folder scanner", true);
        }
        ctx.request_repaint();
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        loop {
            match self.scan_rx.try_recv() {
                Ok(msg) => {
                    if msg.generation != self.scan_generation {
                        continue;
                    }
                    self.scanning = false;
                    match msg.result {
                        Ok(scanned) => {
                            let mut items = Vec::with_capacity(scanned.len());
                            for s in scanned {
                                let id = self.next_id;
                                self.next_id += 1;
                                items.push(MediaItem {
                                    id,
                                    path: s.path,
                                    name: s.name,
                                    stem: s.stem,
                                    ext: s.ext,
                                    size: s.size,
                                    modified: s.modified,
                                    mtime_ns: s.mtime_ns,
                                    live: s.live,
                                    thumb_state: ThumbState::Pending,
                                    thumb_error: None,
                                    thumb_tex: None,
                                });
                            }
                            self.items = items;
                            self.folder = Some(msg.folder);
                            self.apply_sort();
                            self.start_thumbnail_batch(ctx);
                            if let Some(focus) = msg.focus {
                                self.focus_scanned_item(ctx, &focus);
                            }
                        }
                        Err(err) => {
                            self.items.clear();
                            self.id_to_index.clear();
                            self.set_toast(err, true);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if self.scanning {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }

    fn focus_scanned_item(&mut self, ctx: &egui::Context, focus: &Path) {
        // A paired video opens its still photo; a still opens directly.
        for item in &self.items {
            if same_path(&item.path, focus) {
                let id = item.id;
                self.open_item(ctx, id);
                return;
            }
        }
        for item in &self.items {
            if let Some(LivePhoto {
                source: LiveSource::PairedVideo(video),
                ..
            }) = &item.live
            {
                if same_path(video, focus) {
                    let id = item.id;
                    self.open_item(ctx, id);
                    return;
                }
            }
        }
        let name = focus
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| focus.display().to_string());
        self.set_toast(format!("No supported photo found for {name}"), true);
    }

    fn start_thumbnail_batch(&mut self, ctx: &egui::Context) {
        self.thumb_generation += 1;
        let generation = self.thumb_generation;
        self.active_thumb_gen.store(generation, Ordering::SeqCst);
        let jobs: Vec<ThumbJob> = self
            .items
            .iter()
            .map(|it| ThumbJob {
                id: it.id,
                path: it.path.clone(),
                mtime_ns: it.mtime_ns,
                len: it.size,
            })
            .collect();
        self.thumb_total = jobs.len();
        self.thumb_loaded = 0;
        if jobs.is_empty() {
            return;
        }
        let tx = self.thumb_tx.clone();
        let cache = self.cache.clone();
        let active = self.active_thumb_gen.clone();
        let spawn = std::thread::Builder::new()
            .name("lumina-thumbs".to_owned())
            .spawn(move || {
                let tx = Arc::new(Mutex::new(tx));
                jobs.into_par_iter().for_each_with(tx, |tx, job| {
                    if active.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let result = cache.load_or_decode(&job.path, job.mtime_ns, job.len);
                    if active.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    if let Ok(guard) = tx.lock() {
                        let _ = guard.send(ThumbMsg {
                            generation,
                            id: job.id,
                            result,
                        });
                    }
                });
            });
        if spawn.is_err() {
            self.set_toast("Could not start the thumbnail workers", true);
        }
        ctx.request_repaint();
    }

    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        let mut drained = 0usize;
        loop {
            match self.thumb_rx.try_recv() {
                Ok(msg) => {
                    if msg.generation != self.thumb_generation {
                        continue;
                    }
                    let Some(item) = self.id_to_index.get(&msg.id).and_then(|&i| self.items.get_mut(i)) else {
                        continue;
                    };
                    if item.thumb_state != ThumbState::Pending {
                        continue;
                    }
                    self.thumb_loaded = (self.thumb_loaded + 1).min(self.thumb_total.max(1));
                    match msg.result {
                        Ok(image) => {
                            let color = ColorImage::from_rgba_unmultiplied(
                                [image.width() as usize, image.height() as usize],
                                image.as_raw(),
                            );
                            item.thumb_tex = Some(ctx.load_texture(
                                format!("thumb-{}", item.id),
                                color,
                                TextureOptions::LINEAR,
                            ));
                            item.thumb_state = ThumbState::Ready;
                            item.thumb_error = None;
                        }
                        Err(err) => {
                            item.thumb_state = ThumbState::Failed;
                            item.thumb_error = Some(err);
                        }
                    }
                    drained += 1;
                    if drained >= 48 {
                        ctx.request_repaint();
                        break;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// When FFmpeg finishes preparing, thumbnails that previously failed (HEIC/AVIF/JXL) are retried.
    fn maybe_retry_failed_thumbs(&mut self, ctx: &egui::Context) {
        let now_ready = matches!(decoder::ffmpeg_status(), FfmpegStatus::Ready);
        if now_ready && !self.ffmpeg_was_ready {
            self.ffmpeg_was_ready = true;
            let batch_done = self.thumb_loaded >= self.thumb_total;
            let failed: Vec<u64> = if batch_done && !self.items.is_empty() {
                self.items
                    .iter()
                    .filter(|it| it.thumb_state == ThumbState::Failed)
                    .map(|it| it.id)
                    .collect()
            } else {
                Vec::new()
            };
            if !failed.is_empty() {
                let failed_set: HashSet<u64> = failed.into_iter().collect();
                let mut jobs = Vec::new();
                for item in &mut self.items {
                    if failed_set.contains(&item.id) {
                        item.thumb_state = ThumbState::Pending;
                        item.thumb_error = None;
                        jobs.push(ThumbJob {
                            id: item.id,
                            path: item.path.clone(),
                            mtime_ns: item.mtime_ns,
                            len: item.size,
                        });
                    }
                }
                self.thumb_generation += 1;
                let generation = self.thumb_generation;
                self.active_thumb_gen.store(generation, Ordering::SeqCst);
                self.thumb_loaded = self.items.len().saturating_sub(jobs.len());
                self.thumb_total = self.items.len();
                let tx = self.thumb_tx.clone();
                let cache = self.cache.clone();
                let active = self.active_thumb_gen.clone();
                let _ = std::thread::Builder::new()
                    .name("lumina-thumbs-retry".to_owned())
                    .spawn(move || {
                        let tx = Arc::new(Mutex::new(tx));
                        jobs.into_par_iter().for_each_with(tx, |tx, job| {
                            if active.load(Ordering::SeqCst) != generation {
                                return;
                            }
                            let result = cache.load_or_decode(&job.path, job.mtime_ns, job.len);
                            if let Ok(guard) = tx.lock() {
                                let _ = guard.send(ThumbMsg {
                                    generation,
                                    id: job.id,
                                    result,
                                });
                            }
                        });
                    });
                ctx.request_repaint();
            }
        }
    }

    fn poll_export(&mut self) {
        loop {
            match self.export_rx.try_recv() {
                Ok(msg) => {
                    self.exporting = false;
                    match msg.result {
                        Ok(()) => self.set_toast(
                            format!("Exported to {}", msg.path.display()),
                            false,
                        ),
                        Err(err) => self.set_toast(format!("Export failed: {err}"), true),
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GalleryApp: opening items, decoding and inspector threads
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    fn poll_viewer(&mut self, ctx: &egui::Context) {
        loop {
            match self.viewer_rx.try_recv() {
                Ok(ViewerMsg::Decoded {
                    token,
                    item_id,
                    result,
                }) => {
                    if token != self.viewer_generation || self.viewer.item_id != Some(item_id) {
                        continue;
                    }
                    self.handle_decoded(ctx, item_id, result);
                }
                Ok(ViewerMsg::Preview {
                    token,
                    item_id,
                    preview,
                }) => {
                    if token != self.viewer_generation || self.viewer.item_id != Some(item_id) {
                        continue;
                    }
                    self.handle_raw_preview(ctx, preview);
                }
                Ok(ViewerMsg::Inspector {
                    token,
                    item_id,
                    data,
                }) => {
                    if token != self.viewer_generation || self.viewer.item_id != Some(item_id) {
                        continue;
                    }
                    self.inspector.loading = false;
                    match data {
                        Some(d) => {
                            self.inspector.data = Some(d);
                            self.inspector.error = None;
                        }
                        None => {
                            self.inspector.error = Some("Metadata analysis failed".to_owned());
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Show the embedded RAW preview immediately while the full sensor development finishes.
    fn handle_raw_preview(&mut self, ctx: &egui::Context, preview: RgbaImage) {
        if !self.viewer.loading || self.viewer.preview_src.is_some() {
            return;
        }
        let preview = Arc::new(preview);
        self.viewer.main_tex_size = [preview.width().max(1), preview.height().max(1)];
        self.viewer.preview_src = Some(preview);
        self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
        self.viewer.tex_edit_rev = u64::MAX;
        self.viewer.tex_anim_index = None;
        self.viewer.tex_is_anim = false;
        self.sync_viewer_texture(ctx);
    }

    fn handle_decoded(
        &mut self,
        ctx: &egui::Context,
        item_id: u64,
        result: Result<DecodedImage, DecodeError>,
    ) {
        let Some(item) = self.item_cloned(item_id) else {
            return;
        };
        let token = self.viewer_generation;
        match result {
            Ok(decoded) => {
                let DecodedImage {
                    image,
                    meta,
                    animation,
                } = decoded;
                let anim_info = animation.as_ref().map(AnimationInfo::from_animation);
                self.viewer.loading = false;
                self.viewer.error = None;
                self.viewer.meta = Some(meta.clone());
                // New render epoch so the shared texture is rebuilt for this item.
                self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
                self.viewer.tex_edit_rev = u64::MAX;
                self.viewer.tex_anim_index = None;
                self.viewer.tex_is_anim = false;
                match animation {
                    Some(anim) => {
                        let (w, h) = anim
                            .frames
                            .first()
                            .map(|f| f.image.dimensions())
                            .unwrap_or((1, 1));
                        self.viewer.main_tex_size = [w.max(1), h.max(1)];
                        self.viewer.full = None;
                        self.viewer.preview_src = None;
                        self.viewer.animation = Some(anim);
                        self.viewer.anim_playing = true;
                        self.viewer.anim_index = 0;
                        self.viewer.anim_elapsed_ms = 0.0;
                        self.viewer.anim_last_tick = Some(Instant::now());
                        self.viewer.anim_plays_completed = 0;
                        self.viewer.zoom = 1.0;
                        self.viewer.pan = Vec2::ZERO;
                    }
                    None => {
                        let full = Arc::new(image);
                        let preview = Arc::new(decoder::resize_for_display(&full, 3200));
                        self.viewer.main_tex_size = [preview.width().max(1), preview.height().max(1)];
                        self.viewer.preview_src = Some(preview);
                        self.viewer.full = Some(full);
                        self.viewer.animation = None;
                        self.viewer.anim_playing = false;
                    }
                }
                self.sync_viewer_texture(ctx);
                self.spawn_inspector(
                    token,
                    item_id,
                    item.path.clone(),
                    Some(meta),
                    anim_info,
                    item.live.clone(),
                );
            }
            Err(err) => {
                self.viewer.loading = false;
                self.viewer.error = Some(err.to_string());
                self.viewer.full = None;
                self.viewer.preview_src = None;
                self.viewer.animation = None;
                self.spawn_inspector(token, item_id, item.path.clone(), None, None, item.live.clone());
            }
        }
    }

    fn spawn_inspector(
        &mut self,
        token: u64,
        item_id: u64,
        path: PathBuf,
        meta: Option<ImageMeta>,
        animation: Option<AnimationInfo>,
        live: Option<LivePhoto>,
    ) {
        let tx = self.viewer_tx.clone();
        let spawn = std::thread::Builder::new()
            .name("lumina-inspector".to_owned())
            .spawn(move || {
                let data = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    inspector::analyze(&path, meta.as_ref(), animation.as_ref(), live.as_ref())
                }))
                .ok();
                let _ = tx.send(ViewerMsg::Inspector {
                    token,
                    item_id,
                    data,
                });
            });
        if spawn.is_err() {
            self.inspector.loading = false;
            self.inspector.error = Some("Could not start the inspector worker".to_owned());
        }
    }

    fn close_viewer_internal(&mut self) {
        if self.viewer.crop_mode {
            self.finish_crop(true);
        }
        self.viewer.live_player.reset();
        self.viewer = ViewerState::new(QuickEdits::default());
        self.filmstrip.clear();
        self.filmstrip_scroll = false;
        self.inspector = InspectorRuntime::idle();
        self.viewer_generation += 1;
    }

    fn close_viewer(&mut self, _ctx: &egui::Context) {
        self.close_viewer_internal();
        self.mode = AppMode::Gallery;
    }

    fn open_item(&mut self, ctx: &egui::Context, id: u64) {
        if self.viewer.crop_mode {
            self.finish_crop(true);
        }
        let Some(item) = self.item_cloned(id) else {
            return;
        };
        self.viewer_generation += 1;
        let token = self.viewer_generation;
        let edits = self.edit_map.get(&id).cloned().unwrap_or_default();
        self.viewer = ViewerState::new(edits);
        self.viewer.item_id = Some(id);
        self.viewer.loading = true;
        self.inspector = InspectorRuntime {
            loading: true,
            data: None,
            error: None,
        };
        self.filmstrip = self.visible_ids();
        self.filmstrip_scroll = true;
        self.mode = AppMode::Viewer;

        let tx = self.viewer_tx.clone();
        let path = item.path.clone();
        let is_raw = decoder::is_raw_extension(&item.ext);
        let spawn = std::thread::Builder::new()
            .name("lumina-decode".to_owned())
            .spawn(move || {
                // Camera RAW: show the embedded JPEG preview right away, then develop the sensor data.
                if is_raw {
                    let preview = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        decoder::decode_thumbnail(&path, 2400)
                    }));
                    if let Ok(Ok(preview)) = preview {
                        let _ = tx.send(ViewerMsg::Preview {
                            token,
                            item_id: id,
                            preview,
                        });
                    }
                }
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    decoder::decode_image(&path)
                }))
                .unwrap_or_else(|_| {
                    Err(DecodeError::Decode(
                        "The decoder stopped unexpectedly".to_owned(),
                    ))
                });
                let _ = tx.send(ViewerMsg::Decoded {
                    token,
                    item_id: id,
                    result,
                });
            });
        if spawn.is_err() {
            self.viewer.loading = false;
            self.viewer.error = Some("Could not start the decoder worker".to_owned());
            self.spawn_inspector(token, id, item.path.clone(), None, None, item.live.clone());
        }
        ctx.request_repaint();
    }

    /// IDs currently visible in the gallery (search filter + sort order).
    fn visible_ids(&self) -> Vec<u64> {
        let q = self.search.trim().to_lowercase();
        self.items
            .iter()
            .filter(|it| it.matches(&q))
            .map(|it| it.id)
            .collect()
    }

    fn step_item(&mut self, ctx: &egui::Context, delta: isize) {
        if self.filmstrip.is_empty() {
            return;
        }
        let len = self.filmstrip.len() as isize;
        let current = self
            .viewer
            .item_id
            .and_then(|id| self.filmstrip.iter().position(|x| *x == id))
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(len) as usize;
        let id = self.filmstrip[next];
        if Some(id) == self.viewer.item_id {
            return;
        }
        self.open_item(ctx, id);
    }

    fn is_still_ready(&self) -> bool {
        self.viewer.animation.is_none()
            && self.viewer.preview_src.is_some()
            && self.viewer.full.is_some()
            && self.viewer.error.is_none()
    }

    fn store_current_edits(&mut self) {
        let Some(id) = self.viewer.item_id else {
            return;
        };
        if self.viewer.edit.is_identity() {
            self.edit_map.remove(&id);
        } else {
            self.edit_map.insert(id, self.viewer.edit.clone());
        }
    }

    fn on_edit_changed(&mut self, before: QuickEdits) {
        let geometry_changed = self.viewer.edit.rotation != before.rotation
            || self.viewer.edit.flip_h != before.flip_h
            || self.viewer.edit.flip_v != before.flip_v
            || self.viewer.edit.crop != before.crop;
        self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
        if geometry_changed {
            self.viewer.zoom = 1.0;
            self.viewer.pan = Vec2::ZERO;
        }
        self.viewer.live_pinned = false;
        self.store_current_edits();
    }

    fn reset_all_edits(&mut self) {
        self.viewer.crop_mode = false;
        self.viewer.crop_drag = None;
        self.viewer.edit = QuickEdits::default();
        self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
        self.viewer.zoom = 1.0;
        self.viewer.pan = Vec2::ZERO;
        self.viewer.live_pinned = false;
        self.store_current_edits();
    }

    fn enter_crop_mode(&mut self) {
        self.viewer.crop_before = self.viewer.edit.crop;
        self.viewer.crop_mode = true;
        self.viewer.crop_drag = None;
        self.viewer.zoom = 1.0;
        self.viewer.pan = Vec2::ZERO;
        self.viewer.live_pinned = false;
        self.viewer.show_edit = true;
        self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
    }

    fn finish_crop(&mut self, apply: bool) {
        if !self.viewer.crop_mode {
            return;
        }
        self.viewer.crop_mode = false;
        self.viewer.crop_drag = None;
        if apply {
            self.viewer.edit.crop = sanitize_crop(&self.viewer.edit.crop);
        } else {
            self.viewer.edit.crop = self.viewer.crop_before;
        }
        self.viewer.edits_rev = self.viewer.edits_rev.wrapping_add(1);
        self.viewer.zoom = 1.0;
        self.viewer.pan = Vec2::ZERO;
        self.store_current_edits();
    }

    fn toggle_edit_panel(&mut self) {
        if self.viewer.show_edit {
            if self.viewer.crop_mode {
                self.finish_crop(true);
            }
            self.viewer.show_edit = false;
        } else if self.is_still_ready() {
            self.viewer.show_edit = true;
        }
    }

    fn toggle_anim_play(&mut self) {
        let Some(anim) = &self.viewer.animation else {
            return;
        };
        if anim.frames.is_empty() {
            return;
        }
        if self.viewer.anim_playing {
            self.viewer.anim_playing = false;
            self.viewer.anim_last_tick = None;
        } else {
            // Restart from the first frame when a finite animation already played to the end.
            let n = anim.frames.len();
            if let Some(limit) = anim.loop_count {
                if self.viewer.anim_index + 1 >= n && self.viewer.anim_plays_completed >= limit {
                    self.viewer.anim_index = 0;
                    self.viewer.anim_plays_completed = 0;
                    self.viewer.anim_elapsed_ms = 0.0;
                }
            }
            self.viewer.anim_playing = true;
            self.viewer.anim_last_tick = Some(Instant::now());
        }
    }

    fn step_animation_frame(&mut self, delta: isize) {
        let Some(anim) = &self.viewer.animation else {
            return;
        };
        let n = anim.frames.len();
        if n == 0 {
            return;
        }
        let cur = self.viewer.anim_index.min(n - 1) as isize;
        self.viewer.anim_index = (cur + delta).rem_euclid(n as isize) as usize;
        self.viewer.anim_playing = false;
        self.viewer.anim_last_tick = None;
        self.viewer.anim_elapsed_ms = 0.0;
    }
}

// ---------------------------------------------------------------------------------------------
// GalleryApp: textures, animation timing and export
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    /// Upload the still preview (with quick edits) or the current animation frame into `main_tex`.
    fn sync_viewer_texture(&mut self, ctx: &egui::Context) {
        let v = &mut self.viewer;
        if v.error.is_some() {
            return;
        }
        if v.animation.is_some() {
            let idx = {
                let anim = v.animation.as_ref().unwrap();
                if anim.frames.is_empty() {
                    return;
                }
                v.anim_index.min(anim.frames.len() - 1)
            };
            if v.main_tex.is_some() && v.tex_is_anim && v.tex_anim_index == Some(idx) {
                return;
            }
            let frame = &v.animation.as_ref().unwrap().frames[idx].image;
            let color = ColorImage::from_rgba_unmultiplied(
                [frame.width() as usize, frame.height() as usize],
                frame.as_raw(),
            );
            if let Some(tex) = &mut v.main_tex {
                tex.set(color, TextureOptions::LINEAR);
            } else {
                v.main_tex = Some(ctx.load_texture("lumina-main", color, TextureOptions::LINEAR));
            }
            v.main_tex_size = [frame.width().max(1), frame.height().max(1)];
            v.tex_is_anim = true;
            v.tex_anim_index = Some(idx);
            v.tex_edit_rev = v.edits_rev;
            return;
        }
        let Some(src) = v.preview_src.clone() else {
            return;
        };
        if v.main_tex.is_some() && !v.tex_is_anim && v.tex_edit_rev == v.edits_rev {
            return;
        }
        let mut effective = v.edit.clone();
        if v.crop_mode {
            // In crop mode the uncropped, rotated frame stays visible beneath the crop frame.
            effective.crop = [0.0, 0.0, 1.0, 1.0];
        }
        let out = apply_edits(&src, &effective);
        let color = ColorImage::from_rgba_unmultiplied(
            [out.width() as usize, out.height() as usize],
            out.as_raw(),
        );
        if let Some(tex) = &mut v.main_tex {
            tex.set(color, TextureOptions::LINEAR);
        } else {
            v.main_tex = Some(ctx.load_texture("lumina-main", color, TextureOptions::LINEAR));
        }
        v.main_tex_size = [out.width().max(1), out.height().max(1)];
        v.tex_is_anim = false;
        v.tex_anim_index = None;
        v.tex_edit_rev = v.edits_rev;
    }

    fn sync_live_texture(&mut self, ctx: &egui::Context) {
        let seq = self.viewer.live_player.frame_seq();
        if seq == 0 || seq == self.viewer.live_tex_seq {
            return;
        }
        let Some(frame) = self.viewer.live_player.frame() else {
            return;
        };
        let color = ColorImage::from_rgba_unmultiplied(
            [frame.width as usize, frame.height as usize],
            &frame.rgba,
        );
        if let Some(tex) = &mut self.viewer.live_tex {
            tex.set(color, TextureOptions::LINEAR);
        } else {
            self.viewer.live_tex = Some(ctx.load_texture("lumina-live", color, TextureOptions::LINEAR));
        }
        self.viewer.live_tex_seq = seq;
    }

    /// Advance the animation clock using the stored per-frame delays.
    fn advance_animation(&mut self, ctx: &egui::Context) {
        if self.viewer.animation.is_none() {
            return;
        }
        let n = self.viewer.animation.as_ref().map(|a| a.frames.len()).unwrap_or(0);
        if n == 0 {
            return;
        }
        if self.viewer.anim_index >= n {
            self.viewer.anim_index = 0;
        }
        if !self.viewer.anim_playing {
            self.viewer.anim_last_tick = None;
            return;
        }
        let now = Instant::now();
        let dt_ms = match self.viewer.anim_last_tick {
            Some(t) => (now.duration_since(t).as_secs_f64() * 1000.0).clamp(0.0, 250.0),
            None => 0.0,
        };
        self.viewer.anim_last_tick = Some(now);
        self.viewer.anim_elapsed_ms += dt_ms;

        let mut guard = 0;
        while guard < 5000 {
            guard += 1;
            let delay = self
                .viewer
                .animation
                .as_ref()
                .unwrap()
                .frames[self.viewer.anim_index]
                .effective_delay_ms() as f64;
            if self.viewer.anim_elapsed_ms < delay {
                break;
            }
            self.viewer.anim_elapsed_ms -= delay;
            if self.viewer.anim_index + 1 >= n {
                let limit = self.viewer.animation.as_ref().unwrap().loop_count;
                if let Some(limit) = limit {
                    self.viewer.anim_plays_completed =
                        self.viewer.anim_plays_completed.saturating_add(1);
                    if self.viewer.anim_plays_completed >= limit {
                        self.viewer.anim_playing = false;
                        self.viewer.anim_index = n - 1;
                        self.viewer.anim_elapsed_ms = 0.0;
                        self.viewer.anim_last_tick = None;
                        break;
                    }
                }
                self.viewer.anim_index = 0;
            } else {
                self.viewer.anim_index += 1;
            }
        }

        if self.viewer.anim_playing {
            let delay = self.viewer.animation.as_ref().unwrap().frames[self.viewer.anim_index]
                .effective_delay_ms() as f64;
            let remaining = (delay - self.viewer.anim_elapsed_ms).max(1.0);
            ctx.request_repaint_after(Duration::from_millis(remaining.ceil() as u64));
        } else {
            // Make sure the final paused frame is painted.
            ctx.request_repaint();
        }
    }

    fn start_export_dialog(&mut self, item: &MediaItem) {
        let Some(full) = self.viewer.full.clone() else {
            return;
        };
        let edit = self.viewer.edit.clone();
        let format = self.export_format;
        let quality = self.export_quality;
        let default_name = format!("{}_edited.{}", item.stem, format.extension());
        let mut dialog = rfd::FileDialog::new()
            .set_title("Export edited image")
            .add_filter(format.filter_name(), &[format.extension()])
            .set_file_name(&default_name);
        if let Some(dir) = item.path.parent() {
            dialog = dialog.set_directory(dir);
        }
        let Some(mut path) = dialog.save_file() else {
            return;
        };
        // Always use the selected format's extension so the file content matches its name.
        path.set_extension(format.extension());
        self.viewer.export_open = false;
        self.exporting = true;
        let tx = self.export_tx.clone();
        let spawn = std::thread::Builder::new()
            .name("lumina-export".to_owned())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let edited = apply_edits(&full, &edit);
                    decoder::encode_image_file(&edited, &path, format, quality)
                        .map_err(|e| e.to_string())
                }))
                .unwrap_or_else(|_| Err("The encoder stopped unexpectedly".to_owned()));
                let _ = tx.send(ExportMsg { path, result });
            });
        if spawn.is_err() {
            self.exporting = false;
            self.set_toast("Could not start the export worker", true);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// eframe application + gallery mode
// ---------------------------------------------------------------------------------------------

impl eframe::App for GalleryApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_dropped_files(ctx);
        self.poll_scan(ctx);
        self.poll_thumbnails(ctx);
        self.poll_viewer(ctx);
        self.poll_export();
        self.maybe_retry_failed_thumbs(ctx);

        match decoder::ffmpeg_status() {
            FfmpegStatus::Checking | FfmpegStatus::Downloading { .. } => {
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            _ => {}
        }

        match self.mode {
            AppMode::Gallery => self.show_gallery(ctx),
            AppMode::Viewer => self.show_viewer(ctx),
        }

        self.show_toast(ctx);
        self.show_drop_overlay(ctx);
    }
}

impl GalleryApp {
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Option<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .find_map(|f| f.path.clone())
        });
        if let Some(path) = dropped {
            self.open_path(ctx, path);
        }
    }

    fn show_drop_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let rect = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("lumina_drop_overlay"),
        ));
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(10, 20, 36, 190));
        let card = Rect::from_center_size(rect.center(), Vec2::new(420.0, 150.0));
        painter.rect(
            card,
            CornerRadius::same(18),
            Color32::from_rgb(20, 26, 38),
            Stroke::new(1.5_f32, ACCENT_LIGHT),
            StrokeKind::Inside,
        );
        painter.text(
            card.center() - Vec2::new(0.0, 14.0),
            Align2::CENTER_CENTER,
            "Drop a photo or folder",
            FontId::proportional(22.0),
            TEXT_LIGHT,
        );
        painter.text(
            card.center() + Vec2::new(0.0, 22.0),
            Align2::CENTER_CENTER,
            "It opens in Lumina Photos right away",
            FontId::proportional(14.0),
            TEXT_MUTED,
        );
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else {
            return;
        };
        let lifetime = if toast.error { 6.0 } else { 3.5 };
        if toast.created.elapsed().as_secs_f32() > lifetime {
            self.toast = None;
            return;
        }
        let y_offset = match self.mode {
            AppMode::Viewer => -128.0,
            AppMode::Gallery => -26.0,
        };
        let text = toast.text.clone();
        let is_error = toast.error;
        egui::Area::new(egui::Id::new("lumina_toast"))
            .order(egui::Order::Foreground)
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, y_offset))
            .interactable(false)
            .show(ctx, |ui| {
                apply_dark_visuals(ui);
                let fill = if is_error {
                    Color32::from_rgb(70, 26, 32)
                } else {
                    Color32::from_rgb(26, 29, 38)
                };
                let border = if is_error { BAD_RED } else { Color32::from_rgb(70, 76, 94) };
                Frame::NONE
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(18, 10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(truncate_chars(&text, 110))
                                .size(13.0)
                                .color(TEXT_LIGHT),
                        );
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(120));
    }

    // ----- Gallery mode ----------------------------------------------------------------------

    fn show_gallery(&mut self, ctx: &egui::Context) {
        self.show_gallery_top(ctx);
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(GALLERY_BG))
            .show(ctx, |ui| {
                Frame::NONE
                    .inner_margin(Margin {
                        left: 26,
                        right: 26,
                        top: 14,
                        bottom: 0,
                    })
                    .show(ui, |ui| {
                        self.show_collection_header(ui, ctx);
                        ui.add_space(4.0);
                        let clicked = if self.items.is_empty() {
                            self.show_gallery_empty(ui, ctx);
                            None
                        } else {
                            self.show_gallery_grid(ui)
                        };
                        if let Some(id) = clicked {
                            self.open_item(ctx, id);
                        }
                    });
            });
    }

    fn show_gallery_top(&mut self, ctx: &egui::Context) {
        let mut open_folder = false;
        let mut open_file = false;
        let frame = Frame::NONE
            .fill(CARD_WHITE)
            .inner_margin(Margin::symmetric(22, 12));
        egui::TopBottomPanel::top("gallery_top")
            .frame(frame)
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    // Brand mark: a small blue rounded tile with a photo glyph.
                    let (mark_rect, _) = ui.allocate_exact_size(Vec2::new(30.0, 30.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(mark_rect, CornerRadius::same(8), ACCENT);
                    p.circle_filled(mark_rect.center() + Vec2::new(-5.5, -5.0), 3.2, Color32::WHITE);
                    let m1 = mark_rect.left_bottom() + Vec2::new(6.0, -7.0);
                    let m2 = mark_rect.center() + Vec2::new(-1.0, 3.0);
                    let m3 = mark_rect.center() + Vec2::new(4.0, -1.0);
                    let m4 = mark_rect.right_bottom() + Vec2::new(-5.0, -6.5);
                    p.line_segment([m1, m2], Stroke::new(2.0_f32, Color32::WHITE));
                    p.line_segment([m2, m3], Stroke::new(2.0_f32, Color32::WHITE));
                    p.line_segment([m3, m4], Stroke::new(2.0_f32, Color32::WHITE));
                    ui.add_space(2.0);
                    ui.label(RichText::new("Lumina").size(19.0).strong().color(TEXT_DARK));
                    ui.label(RichText::new("Photos").size(19.0).color(TEXT_SUBTLE));

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(primary_button("Open folder")).clicked() {
                            open_folder = true;
                        }
                        if ui.add(secondary_button("Open file")).clicked() {
                            open_file = true;
                        }
                        ui.add_space(4.0);
                        // Search field with an inline clear button.
                        let search_width = (ui.available_width() - 16.0).clamp(160.0, 300.0);
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.search)
                                .hint_text("Search photos…")
                                .desired_width(search_width)
                                .margin(Margin::symmetric(10, 7)),
                        );
                        if !self.search.is_empty() {
                            if ui.small_button("Clear").clicked() {
                                self.search.clear();
                            }
                        }
                        let _ = resp;
                    });
                });
            });
        if open_folder {
            self.pick_folder(ctx);
        }
        if open_file {
            self.pick_file(ctx);
        }
    }

    fn pick_folder(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new().set_title("Choose a photo folder");
        if let Some(dir) = &self.folder {
            dialog = dialog.set_directory(dir);
        }
        if let Some(dir) = dialog.pick_folder() {
            self.start_scan(ctx, dir, None);
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Open a photo")
            .add_filter(
                "Images",
                &[
                    "jpg", "jpeg", "png", "apng", "gif", "webp", "bmp", "ico", "tga", "tif",
                    "tiff", "qoi", "dds", "hdr", "exr", "heic", "heif", "hif", "avif", "jxl",
                    "cr2", "cr3", "nef", "arw", "dng", "raf", "orf", "rw2", "pef",
                ],
            );
        if let Some(dir) = &self.folder {
            dialog = dialog.set_directory(dir);
        }
        if let Some(file) = dialog.pick_file() {
            self.open_path(ctx, file);
        }
    }

    fn show_collection_header(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let filtered_count = self
            .items
            .iter()
            .filter(|it| it.matches(&self.search.trim().to_lowercase()))
            .count();
        let total = self.items.len();
        let title = self
            .folder
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Gallery".to_owned());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(title).size(26.0).strong().color(TEXT_DARK));
                let query = self.search.trim();
                let mut subtitle = if query.is_empty() {
                    format!("{total} {}", if total == 1 { "item" } else { "items" })
                } else {
                    format!("{filtered_count} of {total} items")
                };
                let live_count = self.items.iter().filter(|i| i.live.is_some()).count();
                if live_count > 0 {
                    subtitle.push_str(&format!(
                        "  ·  {live_count} Live {}",
                        if live_count == 1 { "Photo" } else { "Photos" }
                    ));
                }
                let raw_count = self
                    .items
                    .iter()
                    .filter(|i| decoder::is_raw_extension(&i.ext))
                    .count();
                if raw_count > 0 {
                    subtitle.push_str(&format!("  ·  {raw_count} RAW"));
                }
                if self.scanning {
                    subtitle.push_str("  ·  scanning…");
                }
                ui.label(RichText::new(subtitle).size(12.5).color(TEXT_SUBTLE));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let before = self.sort;
                egui::ComboBox::from_id_salt("gallery_sort")
                    .selected_text(RichText::new(self.sort.label()).size(12.5).color(TEXT_DARK))
                    .width(176.0)
                    .show_ui(ui, |ui| {
                        for mode in SortMode::ALL {
                            ui.selectable_value(&mut self.sort, mode, mode.label());
                        }
                    });
                if self.sort != before {
                    self.apply_sort();
                }
                ui.label(RichText::new("Sort").size(12.0).color(TEXT_SUBTLE));
            });
        });

        // FFmpeg sidecar status + thumbnail progress.
        let status = decoder::ffmpeg_status();
        let show_thumb_progress = self.thumb_total > 0 && self.thumb_loaded < self.thumb_total;
        let show_status = !matches!(status, FfmpegStatus::Ready);
        if show_status || show_thumb_progress {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if show_thumb_progress {
                    ui.add(egui::Spinner::new().size(11.0).color(ACCENT));
                    ui.label(
                        RichText::new(format!(
                            "Building previews {}/{}",
                            self.thumb_loaded.min(self.thumb_total),
                            self.thumb_total
                        ))
                        .size(11.5)
                        .color(TEXT_SUBTLE),
                    );
                    ui.add(
                        egui::ProgressBar::new(
                            (self.thumb_loaded as f32 / self.thumb_total.max(1) as f32).clamp(0.0, 1.0),
                        )
                        .desired_width(110.0)
                        .desired_height(5.0)
                        .fill(ACCENT),
                    );
                }
                if show_status {
                    ui.add_space(6.0);
                    ffmpeg_status_widget(ui, ctx, &status, false);
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Gallery grid and tile rendering
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    fn show_gallery_grid(&mut self, ui: &mut Ui) -> Option<u64> {
        let query = self.search.trim().to_lowercase();
        let indices: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.matches(&query))
            .map(|(i, _)| i)
            .collect();
        if indices.is_empty() {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No photos match your search").size(18.0).strong().color(TEXT_DARK));
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("Nothing in this folder matches “{}”.", self.search.trim()))
                        .size(13.0)
                        .color(TEXT_SUBTLE),
                );
                ui.add_space(10.0);
                if ui.add(secondary_button("Clear search")).clicked() {
                    self.search.clear();
                }
            });
            return None;
        }

        // Reserve room for the vertical scrollbar so the last column is never hidden under it.
        let avail_w = (ui.available_width() - 12.0).max(120.0);
        let gap = 6.0_f32;
        let target = 196.0_f32;
        let cols = (((avail_w + gap) / (target + gap)).floor() as usize).max(1);
        let cell = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor().max(72.0);
        let tile = Vec2::splat(cell);
        let grouped = self.sort.grouped_by_day();
        let items = &self.items;
        let mut clicked: Option<u64> = None;
        let mut visible_ids: HashSet<u64> = HashSet::new();
        let mut missing_visible: Vec<u64> = Vec::new();

        egui::ScrollArea::vertical()
            .id_salt("gallery_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(avail_w);
                ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                if grouped {
                    let mut pos = 0usize;
                    while pos < indices.len() {
                        let day = day_number(items[indices[pos]].modified);
                        let mut end = pos + 1;
                        while end < indices.len() && day_number(items[indices[end]].modified) == day {
                            end += 1;
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            ui.label(RichText::new(day_label(day)).size(17.0).strong().color(TEXT_DARK));
                            ui.label(
                                RichText::new(format!("{} items", end - pos))
                                    .size(12.0)
                                    .color(TEXT_SUBTLE),
                            );
                        });
                        ui.add_space(2.0);
                        paint_tile_rows(
                            ui,
                            items,
                            &indices[pos..end],
                            cols,
                            tile,
                            gap,
                            &mut clicked,
                            &mut visible_ids,
                            &mut missing_visible,
                        );
                        pos = end;
                    }
                } else {
                    paint_tile_rows(
                        ui,
                        items,
                        &indices,
                        cols,
                        tile,
                        gap,
                        &mut clicked,
                        &mut visible_ids,
                        &mut missing_visible,
                    );
                }
                ui.add_space(28.0);
            });

        // Re-upload thumbnails that were evicted while off-screen (one frame later via repaint).
        let mut reloaded_any = false;
        for id in missing_visible {
            if self.ensure_thumbnail_texture(ui.ctx(), id) {
                reloaded_any = true;
            }
        }
        // Keep GPU texture memory bounded: drop textures that are currently off-screen.
        if self.items.iter().filter(|it| it.thumb_tex.is_some()).count() > THUMB_TEX_CAP {
            for item in &mut self.items {
                if item.thumb_tex.is_some() && !visible_ids.contains(&item.id) {
                    item.thumb_tex = None;
                }
            }
        }
        if reloaded_any {
            ui.ctx().request_repaint();
        }
        clicked
    }

    /// Upload the thumbnail texture for one item on demand (used after GPU texture eviction).
    fn ensure_thumbnail_texture(&mut self, ctx: &egui::Context, id: u64) -> bool {
        let Some(&idx) = self.id_to_index.get(&id) else {
            return false;
        };
        let cache = self.cache.clone();
        let item = &mut self.items[idx];
        if item.thumb_tex.is_some() || item.thumb_state != ThumbState::Ready {
            return false;
        }
        let path = item.path.clone();
        let mtime_ns = item.mtime_ns;
        let len = item.size;
        match cache.load_or_decode(&path, mtime_ns, len) {
            Ok(image) => {
                let color = ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize],
                    image.as_raw(),
                );
                item.thumb_tex = Some(ctx.load_texture(
                    format!("thumb-{id}"),
                    color,
                    TextureOptions::LINEAR,
                ));
                true
            }
            Err(err) => {
                item.thumb_state = ThumbState::Failed;
                item.thumb_error = Some(err);
                false
            }
        }
    }

    /// Keep thumbnail textures ready for a window of filmstrip items around the current photo.
    fn ensure_filmstrip_textures(&mut self, ctx: &egui::Context, radius: usize) {
        let Some(cur) = self
            .viewer
            .item_id
            .and_then(|id| self.filmstrip.iter().position(|x| *x == id))
        else {
            return;
        };
        let start = cur.saturating_sub(radius);
        let end = (cur + radius + 1).min(self.filmstrip.len());
        let ids: Vec<u64> = self.filmstrip[start..end].to_vec();
        let mut loaded = false;
        for id in ids {
            if self.ensure_thumbnail_texture(ctx, id) {
                loaded = true;
            }
        }
        if loaded {
            ctx.request_repaint();
        }
    }

    fn show_gallery_empty(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        let mut open_folder = false;
        let mut open_file = false;
        let scanning = self.scanning;
        let has_folder = self.folder.is_some();
        ui.allocate_ui_with_layout(
            ui.available_size(),
            Layout::top_down(Align::Center),
            |ui| {
                ui.add_space((ui.available_height() * 0.14).max(18.0));
                if scanning {
                    ui.add(egui::Spinner::new().size(30.0).color(ACCENT));
                    ui.add_space(10.0);
                    ui.label(RichText::new("Scanning folder…").size(18.0).strong().color(TEXT_DARK));
                    return;
                }
                // Hero mark
                let (mark, _) = ui.allocate_exact_size(Vec2::new(74.0, 74.0), Sense::hover());
                let p = ui.painter();
                p.rect_filled(mark, CornerRadius::same(20), ACCENT);
                p.rect(
                    Rect::from_center_size(mark.center(), Vec2::new(42.0, 32.0)).translate(Vec2::new(0.0, -3.0)),
                    CornerRadius::same(7),
                    Color32::TRANSPARENT,
                    Stroke::new(2.2_f32, Color32::WHITE),
                    StrokeKind::Inside,
                );
                p.circle_filled(mark.center() + Vec2::new(-10.0, -10.0), 4.0, Color32::WHITE);
                let a = mark.center() + Vec2::new(-15.0, 10.0);
                let b = mark.center() + Vec2::new(-3.0, -2.0);
                let c = mark.center() + Vec2::new(4.0, 4.0);
                let d = mark.center() + Vec2::new(10.0, -1.0);
                let e = mark.center() + Vec2::new(17.0, 9.0);
                for (p1, p2) in [(a, b), (b, c), (c, d), (d, e)] {
                    p.line_segment([p1, p2], Stroke::new(2.2_f32, Color32::WHITE));
                }
                ui.add_space(14.0);
                if has_folder {
                    ui.label(RichText::new("No supported photos in this folder").size(23.0).strong().color(TEXT_DARK));
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Pick another folder, or drop photos here. Paired .MOV files are grouped with their stills automatically.")
                            .size(13.5)
                            .color(TEXT_SUBTLE),
                    );
                } else {
                    ui.label(RichText::new("Your photos, up close.").size(26.0).strong().color(TEXT_DARK));
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Browse photos, camera RAW files, next-gen stills, animations and Live Photos in one place.")
                            .size(14.0)
                            .color(TEXT_SUBTLE),
                    );
                }
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if ui.add(primary_button("Open folder")).clicked() {
                        open_folder = true;
                    }
                    if ui.add(secondary_button("Open file")).clicked() {
                        open_file = true;
                    }
                });
                ui.add_space(18.0);
                ui.label(
                    RichText::new("JPG · PNG · APNG · GIF · WebP · BMP · ICO · TGA · TIFF · QOI · DDS · HDR · EXR")
                        .size(11.5)
                        .color(TEXT_SUBTLE),
                );
                ui.label(
                    RichText::new("RAW: CR2 CR3 NEF ARW DNG RAF ORF RW2 PEF  ·  Next-gen: HEIC HEIF HIF AVIF JXL  ·  Live Photos & Motion Photos")
                        .size(11.5)
                        .color(TEXT_SUBTLE),
                );
                ui.add_space(10.0);
                ui.label(RichText::new("Tip: you can also drag and drop a file or folder onto this window.").size(11.5).italics().color(TEXT_SUBTLE));
            },
        );
        if open_folder {
            self.pick_folder(ctx);
        }
        if open_file {
            self.pick_file(ctx);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_tile_rows(
    ui: &mut Ui,
    items: &[MediaItem],
    indices: &[usize],
    cols: usize,
    tile: Vec2,
    gap: f32,
    clicked: &mut Option<u64>,
    visible_ids: &mut HashSet<u64>,
    missing_visible: &mut Vec<u64>,
) {
    for row in indices.chunks(cols.max(1)) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
            for &idx in row {
                paint_media_tile(
                    ui,
                    &items[idx],
                    tile,
                    clicked,
                    visible_ids,
                    missing_visible,
                );
            }
        });
    }
}

fn paint_media_tile(
    ui: &mut Ui,
    item: &MediaItem,
    tile: Vec2,
    clicked: &mut Option<u64>,
    visible_ids: &mut HashSet<u64>,
    missing_visible: &mut Vec<u64>,
) {
    let (rect, resp) = ui.allocate_exact_size(tile, Sense::click());
    // Off-screen tiles are only allocated (so scrolling stays correct) and never painted.
    if !ui.is_rect_visible(rect) {
        if resp.clicked() {
            *clicked = Some(item.id);
        }
        return;
    }
    visible_ids.insert(item.id);
    if item.thumb_tex.is_none() && item.thumb_state == ThumbState::Ready {
        missing_visible.push(item.id);
    }
    let rounding = CornerRadius::same(12);
    let painter = ui.painter_at(rect);
    let hovered = resp.hovered();

    match (&item.thumb_tex, item.thumb_state) {
        (Some(tex), ThumbState::Ready) => {
            let uv = cover_uv(tex.size()[0] as f32, tex.size()[1] as f32, rect.width() / rect.height().max(1.0));
            egui::Image::new(egui::load::SizedTexture::new(tex.id(), rect.size()))
                .uv(uv)
                .corner_radius(rounding)
                .paint_at(ui, rect);
        }
        (_, ThumbState::Failed) => {
            painter.rect_filled(rect, rounding, Color32::from_rgb(235, 237, 242));
            paint_photo_glyph(ui, rect, Color32::from_rgb(165, 171, 184));
            painter.text(
                pos2(rect.center().x, rect.center().y + 26.0),
                Align2::CENTER_CENTER,
                "No preview",
                FontId::proportional(11.0),
                Color32::from_rgb(130, 136, 150),
            );
        }
        _ => {
            painter.rect_filled(rect, rounding, Color32::from_rgb(233, 235, 240));
            paint_photo_glyph(ui, rect, Color32::from_rgb(176, 182, 195));
        }
    }

    // Hover veil + filename chip.
    if hovered {
        painter.rect_stroke(rect.shrink(1.0), rounding, Stroke::new(2.0_f32, Color32::WHITE), StrokeKind::Inside);
        painter.rect_stroke(rect.shrink(0.5), rounding, Stroke::new(1.0_f32, Color32::from_black_alpha(45)), StrokeKind::Inside);
        let chip = Rect::from_min_max(
            pos2(rect.left() + 8.0, rect.bottom() - 34.0),
            pos2(rect.right() - 8.0, rect.bottom() - 8.0),
        );
        painter.rect_filled(chip, CornerRadius::same(8), Color32::from_rgba_unmultiplied(14, 15, 20, 185));
        let chip_painter = ui.painter_at(chip);
        let label = truncate_chars(&item.name, ((chip.width() / 7.0).max(6.0)) as usize);
        chip_painter.text(
            pos2(chip.left() + 9.0, chip.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(12.0),
            Color32::WHITE,
        );
    }

    // LIVE pill (top-left of the tile).
    if item.live.is_some() {
        let pill = Rect::from_min_size(pos2(rect.left() + 8.0, rect.top() + 8.0), Vec2::new(54.0, 22.0));
        painter.rect_filled(pill, CornerRadius::same(11), Color32::from_rgba_unmultiplied(14, 15, 20, 205));
        painter.circle_filled(pos2(pill.left() + 12.0, pill.center().y), 3.2, LIVE_RED);
        painter.text(
            pos2(pill.left() + 20.0, pill.center().y),
            Align2::LEFT_CENTER,
            "LIVE",
            FontId::proportional(10.0),
            Color32::WHITE,
        );
    }

    // Format badge (RAW / next-gen / ANIM) top-right.
    if let Some(label) = item_badge(&item.ext) {
        let badge = Rect::from_min_size(pos2(rect.right() - 8.0 - 40.0, rect.top() + 8.0), Vec2::new(40.0, 22.0));
        painter.rect_filled(badge, CornerRadius::same(7), badge_color(&item.ext));
        painter.text(
            badge.center(),
            Align2::CENTER_CENTER,
            truncate_chars(&label, 5),
            FontId::proportional(10.0),
            Color32::WHITE,
        );
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *clicked = Some(item.id);
    }

    // Tooltip with the essential file facts.
    let mut tip = format!(
        "{}\n{} · {}",
        item.name,
        decoder::format_label(&item.ext),
        human_size(item.size)
    );
    if let Some(live) = &item.live {
        tip.push_str(&format!("\n{} · {}", live.short_label(), live.video_name()));
    }
    if let Some(t) = item.modified {
        tip.push_str(&format!("\n{}", file_time_label(Some(t))));
    }
    if item.thumb_state == ThumbState::Failed {
        if let Some(err) = &item.thumb_error {
            tip.push_str(&format!("\nPreview: {}", truncate_chars(err, 140)));
        }
    }
    let _ = resp.on_hover_text(tip);
}

// ---------------------------------------------------------------------------------------------
// Viewer chrome: top bar, filmstrip, side panels
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    fn show_viewer(&mut self, ctx: &egui::Context) {
        if self.handle_viewer_keys(ctx) {
            return;
        }
        let Some(item) = self.viewer.item_id.and_then(|id| self.item_cloned(id)) else {
            self.close_viewer(ctx);
            return;
        };

        // 1. Top bar
        let mut go_back = false;
        let mut toggle_inspector = false;
        let mut toggle_edit = false;
        let mut toggle_export = false;
        let mut reset_zoom = false;
        {
            let still_ready = self.is_still_ready();
            let frame = Frame::NONE
                .fill(TOPBAR_BG)
                .inner_margin(Margin::symmetric(14, 10));
            egui::TopBottomPanel::top("viewer_top")
                .frame(frame)
                .resizable(false)
                .show(ctx, |ui| {
                    apply_dark_visuals(ui);
                    ui.horizontal(|ui| {
                        if ui
                            .add(dark_button("←  Gallery", Color32::from_rgb(34, 36, 46), TEXT_LIGHT))
                            .on_hover_text("Back to gallery (Esc)")
                            .clicked()
                        {
                            go_back = true;
                        }
                        ui.add_space(4.0);
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&item.name).size(14.0).strong().color(TEXT_LIGHT))
                                    .truncate(),
                            );
                            let pos = self
                                .viewer
                                .item_id
                                .and_then(|id| self.filmstrip.iter().position(|x| *x == id))
                                .map(|i| i + 1)
                                .unwrap_or(1);
                            let mut sub = format!("{} of {}", pos, self.filmstrip.len().max(1));
                            sub.push_str(&format!("  ·  {}", decoder::format_label(&item.ext)));
                            if let Some(live) = &item.live {
                                sub.push_str("  ·  ");
                                sub.push_str(&live.short_label());
                            }
                            ui.label(RichText::new(sub).size(11.0).color(TEXT_MUTED));
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(toggle_button("Inspector", self.inspector_open))
                                .on_hover_text("Toggle the 3uViewer-style inspector (I)")
                                .clicked()
                            {
                                toggle_inspector = true;
                            }
                            if still_ready {
                                if self.exporting {
                                    let _ = ui.add_enabled(false, secondary_button("Exporting…"));
                                } else if ui
                                    .add(toggle_button("Export", self.viewer.export_open))
                                    .on_hover_text("Export the edited photo as PNG, JPG or WebP")
                                    .clicked()
                                {
                                    toggle_export = true;
                                }
                                if ui
                                    .add(toggle_button("Edit", self.viewer.show_edit))
                                    .on_hover_text("Non-destructive quick edits (E)")
                                    .clicked()
                                {
                                    toggle_edit = true;
                                }
                            }
                            if !self.viewer.crop_mode {
                                let pct = (self.viewer.zoom * 100.0).round() as i32;
                                if ui
                                    .add(dark_button(
                                        &format!("{pct}%"),
                                        Color32::from_rgb(27, 29, 37),
                                        TEXT_LIGHT,
                                    ))
                                    .on_hover_text("Current zoom · click to fit to window (0)")
                                    .clicked()
                                {
                                    reset_zoom = true;
                                }
                            }
                        });
                    });
                });
        }
        if go_back {
            self.close_viewer(ctx);
            return;
        }
        if toggle_inspector {
            self.inspector_open = !self.inspector_open;
        }
        if toggle_export {
            self.viewer.export_open = !self.viewer.export_open;
        }
        if toggle_edit {
            self.toggle_edit_panel();
        }
        if reset_zoom {
            self.viewer.zoom = 1.0;
            self.viewer.pan = Vec2::ZERO;
        }

        // 2. Filmstrip (make sure nearby thumbnails have GPU textures even after eviction)
        self.ensure_filmstrip_textures(ctx, 36);
        let scroll_pending = self.filmstrip_scroll;
        self.filmstrip_scroll = false;
        if let Some(next_id) = self.show_filmstrip(ctx, &item, scroll_pending) {
            if Some(next_id) != self.viewer.item_id {
                self.open_item(ctx, next_id);
                return;
            }
        }

        // 3. Inspector sidebar
        if self.inspector_open {
            let panel_frame = Frame::NONE
                .fill(Color32::from_rgb(17, 18, 22))
                .inner_margin(Margin::same(0));
            egui::SidePanel::right("inspector_panel")
                .resizable(true)
                .default_width(372.0)
                .width_range(310.0..=580.0)
                .frame(panel_frame)
                .show(ctx, |ui| {
                    inspector::show_inspector(
                        ui,
                        self.inspector.data.as_ref(),
                        self.inspector.loading,
                        self.inspector.error.as_deref(),
                    );
                });
        }

        // 4. Edit sidebar
        if self.viewer.show_edit && self.is_still_ready() {
            let panel_frame = Frame::NONE
                .fill(TOPBAR_BG)
                .inner_margin(Margin::symmetric(16, 12));
            egui::SidePanel::left("edit_panel")
                .resizable(false)
                .exact_width(292.0)
                .frame(panel_frame)
                .show(ctx, |ui| {
                    self.show_edit_panel(ui);
                });
        }

        // 5. Canvas
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(VIEWER_BG))
            .show(ctx, |ui| {
                self.show_canvas(ui, ctx, &item);
            });

        // 6. Export popover
        self.show_export_window(ctx, &item);
    }

    /// Handle viewer keyboard shortcuts. Returns true when the frame should stop rendering
    /// (the viewer was closed or the item changed and the next frame must rebuild the layout).
    fn handle_viewer_keys(&mut self, ctx: &egui::Context) -> bool {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.viewer.export_open {
                self.viewer.export_open = false;
            } else if self.viewer.crop_mode {
                // Esc cancels cropping without leaving the current photo.
                self.finish_crop(false);
            } else {
                self.close_viewer(ctx);
                return true;
            }
        }
        let focused = ctx.memory(|m| m.focused()).is_some();
        if focused {
            return false;
        }
        let (left, right, space, key_i, key_e, zero) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::Space),
                i.key_pressed(egui::Key::I),
                i.key_pressed(egui::Key::E),
                i.key_pressed(egui::Key::Num0),
            )
        });
        if left && !self.viewer.crop_mode {
            self.step_item(ctx, -1);
            return true;
        }
        if right && !self.viewer.crop_mode {
            self.step_item(ctx, 1);
            return true;
        }
        if zero && !self.viewer.crop_mode {
            self.viewer.zoom = 1.0;
            self.viewer.pan = Vec2::ZERO;
        }
        if self.viewer.loading || self.viewer.error.is_some() {
            return false;
        }
        if space && !self.viewer.crop_mode {
            if self.viewer.animation.is_some() {
                self.toggle_anim_play();
            } else if self.is_still_ready() && self.viewer.edit.is_identity() {
                self.viewer.live_pinned = !self.viewer.live_pinned;
            }
        }
        if key_i {
            self.inspector_open = !self.inspector_open;
        }
        if key_e {
            self.toggle_edit_panel();
        }
        false
    }

    fn show_filmstrip(
        &self,
        ctx: &egui::Context,
        current: &MediaItem,
        scroll_pending: bool,
    ) -> Option<u64> {
        let frame = Frame::NONE
            .fill(TOPBAR_BG)
            .inner_margin(Margin::symmetric(12, 8));
        let mut clicked: Option<u64> = None;
        egui::TopBottomPanel::bottom("viewer_filmstrip")
            .frame(frame)
            .resizable(false)
            .exact_height(102.0)
            .show(ctx, |ui| {
                apply_dark_visuals(ui);
                egui::ScrollArea::horizontal()
                    .id_salt("filmstrip_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                            for id in &self.filmstrip {
                                let Some(&idx) = self.id_to_index.get(id) else {
                                    continue;
                                };
                                let it = &self.items[idx];
                                let selected = Some(it.id) == self.viewer.item_id;
                                let (rect, resp) = ui.allocate_exact_size(Vec2::new(98.0, 78.0), Sense::click());
                                let rounding = CornerRadius::same(8);
                                let painter = ui.painter_at(rect);
                                if let Some(tex) = &it.thumb_tex {
                                    let uv = cover_uv(
                                        tex.size()[0] as f32,
                                        tex.size()[1] as f32,
                                        rect.width() / rect.height(),
                                    );
                                    egui::Image::new(egui::load::SizedTexture::new(tex.id(), rect.size()))
                                        .uv(uv)
                                        .corner_radius(rounding)
                                        .paint_at(ui, rect);
                                } else {
                                    painter.rect_filled(rect, rounding, CARD_DARK_2);
                                    paint_photo_glyph(ui, rect, Color32::from_rgb(86, 92, 108));
                                }
                                if it.live.is_some() {
                                    painter.circle_filled(pos2(rect.left() + 9.0, rect.top() + 9.0), 3.2, LIVE_RED);
                                }
                                if selected {
                                    painter.rect_stroke(
                                        rect.expand(1.5),
                                        CornerRadius::same(9),
                                        Stroke::new(2.0_f32, ACCENT_LIGHT),
                                        StrokeKind::Outside,
                                    );
                                } else if resp.hovered() {
                                    painter.rect_stroke(
                                        rect,
                                        rounding,
                                        Stroke::new(1.0_f32, Color32::from_white_alpha(110)),
                                        StrokeKind::Inside,
                                    );
                                }
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    clicked = Some(it.id);
                                }
                                let name = it.name.clone();
                                let _ = resp.on_hover_text(name);
                                if selected && scroll_pending {
                                    ui.scroll_to_rect(rect, Some(Align::Center));
                                }
                            }
                        });
                    });
            });
        let _ = current;
        clicked
    }
}

// ---------------------------------------------------------------------------------------------
// Edit panel and export popover
// ---------------------------------------------------------------------------------------------

impl GalleryApp {
    fn show_edit_panel(&mut self, ui: &mut Ui) {
        apply_dark_visuals(ui);
        let still_ready = self.is_still_ready();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Edit").size(18.0).strong().color(TEXT_LIGHT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if still_ready
                    && ui
                        .add(secondary_button("Reset all"))
                        .on_hover_text("Discard all quick edits for this photo")
                        .clicked()
                {
                    self.reset_all_edits();
                }
            });
        });
        ui.label(
            RichText::new("Non-destructive · the original file is never changed")
                .size(10.5)
                .color(TEXT_MUTED),
        );
        ui.add_space(6.0);
        ui.separator();
        if !still_ready {
            ui.add_space(12.0);
            ui.label(RichText::new("Edits are available for still images.").size(12.0).color(TEXT_MUTED));
            return;
        }

        let before = self.viewer.edit.clone();
        if self.viewer.crop_mode {
            ui.add_space(4.0);
            edit_section_title(ui, "Crop");
            ui.label(
                RichText::new("Drag inside the frame to move it. Drag an edge or corner handle to resize. The crop is applied after rotation and flips, before colour adjustments.")
                    .size(11.5)
                    .color(TEXT_MUTED),
            );
            ui.add_space(6.0);
            let crop = self.viewer.edit.crop;
            ui.label(
                RichText::new(format!(
                    "X {:.1}%   Y {:.1}%   Width {:.1}%   Height {:.1}%",
                    crop[0] * 100.0,
                    crop[1] * 100.0,
                    crop[2] * 100.0,
                    crop[3] * 100.0
                ))
                .size(11.5)
                .color(TEXT_LIGHT),
            );
            ui.add_space(8.0);
            if ui.add_sized([ui.available_width(), 32.0], primary_button("Apply crop")).clicked() {
                self.finish_crop(true);
            }
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if ui.add(secondary_button("Reset crop")).clicked() {
                    self.viewer.edit.crop = [0.0, 0.0, 1.0, 1.0];
                    self.viewer.crop_drag = None;
                }
                if ui.add(secondary_button("Cancel")).clicked() {
                    self.finish_crop(false);
                }
            });
            return;
        }

        // Transform
        ui.add_space(4.0);
        edit_section_title(ui, "Transform");
        ui.horizontal(|ui| {
            if ui.add(secondary_button("Rotate left")).clicked() {
                self.viewer.edit.rotation = (self.viewer.edit.rotation + 3) % 4;
            }
            if ui.add(secondary_button("Rotate right")).clicked() {
                self.viewer.edit.rotation = (self.viewer.edit.rotation + 1) % 4;
            }
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            if ui.add(toggle_button("Flip H", self.viewer.edit.flip_h)).clicked() {
                self.viewer.edit.flip_h = !self.viewer.edit.flip_h;
            }
            if ui.add(toggle_button("Flip V", self.viewer.edit.flip_v)).clicked() {
                self.viewer.edit.flip_v = !self.viewer.edit.flip_v;
            }
        });
        ui.label(
            RichText::new(format!(
                "Rotation: {}°{}",
                self.viewer.edit.rotation as u32 * 90,
                match (self.viewer.edit.flip_h, self.viewer.edit.flip_v) {
                    (true, true) => " · flipped H+V",
                    (true, false) => " · flipped H",
                    (false, true) => " · flipped V",
                    (false, false) => "",
                }
            ))
            .size(11.0)
            .color(TEXT_MUTED),
        );

        // Crop
        ui.add_space(8.0);
        edit_section_title(ui, "Crop");
        ui.horizontal(|ui| {
            if ui.add(secondary_button("Crop…")).clicked() {
                self.enter_crop_mode();
            }
            if self.viewer.edit.has_crop() {
                if ui.add(secondary_button("Clear crop")).clicked() {
                    self.viewer.edit.crop = [0.0, 0.0, 1.0, 1.0];
                }
                ui.label(RichText::new("Custom crop active").size(11.0).color(ACCENT_LIGHT));
            }
        });

        // Light
        ui.add_space(8.0);
        edit_section_title(ui, "Light");
        ui.add(
            egui::Slider::new(&mut self.viewer.edit.exposure, -3.0..=3.0)
                .text("Exposure (EV)")
                .fixed_decimals(2)
                .step_by(0.05),
        );
        let mut contrast_pct = self.viewer.edit.contrast * 100.0;
        if ui
            .add(egui::Slider::new(&mut contrast_pct, -100.0..=100.0).text("Contrast"))
            .changed()
        {
            self.viewer.edit.contrast = (contrast_pct / 100.0).clamp(-1.0, 1.0);
        }
        ui.add_space(4.0);
        if self.viewer.edit.has_light() {
            if ui.add(secondary_button("Reset light")).clicked() {
                self.viewer.edit.exposure = 0.0;
                self.viewer.edit.contrast = 0.0;
            }
        }

        // Commit any changes from this frame.
        if self.viewer.edit != before {
            self.on_edit_changed(before);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(4.0);
        ui.label(
            RichText::new("Adjustments preview quickly on screen. Export always re-applies them to the full-resolution image.")
                .size(11.0)
                .color(TEXT_MUTED),
        );
    }

    fn show_export_window(&mut self, ctx: &egui::Context, item: &MediaItem) {
        if !self.viewer.export_open {
            return;
        }
        let Some(full) = self.viewer.full.clone() else {
            self.viewer.export_open = false;
            return;
        };
        let (w, h) = edited_dimensions(full.width(), full.height(), &self.viewer.edit);
        let format = self.export_format;
        let mut save_requested = false;
        let mut cancel_requested = false;
        egui::Window::new("export_window")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::RIGHT_TOP, Vec2::new(-16.0, 64.0))
            .frame(
                Frame::NONE
                    .fill(CARD_DARK)
                    .stroke(Stroke::new(1.0_f32, BORDER_DARK))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(16)),
            )
            .show(ctx, |ui| {
                apply_dark_visuals(ui);
                ui.set_width(304.0);
                ui.label(RichText::new("Export edited image").size(16.0).strong().color(TEXT_LIGHT));
                ui.label(
                    RichText::new(format!("{} · full resolution", truncate_chars(&item.name, 34)))
                        .size(11.0)
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);
                edit_section_title(ui, "Format");
                ui.horizontal(|ui| {
                    for f in [ExportFormat::Png, ExportFormat::Jpg, ExportFormat::Webp] {
                        if ui
                            .add(toggle_button(f.label(), self.export_format == f))
                            .clicked()
                        {
                            self.export_format = f;
                        }
                    }
                });
                ui.add_space(8.0);
                match self.export_format {
                    ExportFormat::Png => {
                        ui.label(
                            RichText::new("Lossless RGBA. Keeps transparency and is ideal for archiving.")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    }
                    ExportFormat::Jpg => {
                        ui.add(
                            egui::Slider::new(&mut self.export_quality, 1..=100).text("JPG quality"),
                        );
                        ui.label(
                            RichText::new("Transparent pixels are composited onto white.")
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    }
                    ExportFormat::Webp => {
                        ui.label(
                            RichText::new("Lossless WebP (RGBA). Small files with no quality loss.")
                                .size(11.5)
                                .color(TEXT_MUTED),
                        );
                    }
                }
                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!(
                        "Output: {} × {} px · {}",
                        w,
                        h,
                        self.export_format.label()
                    ))
                    .size(12.0)
                    .color(TEXT_LIGHT),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.add(primary_button("Save as…")).clicked() {
                        save_requested = true;
                    }
                    if ui.add(secondary_button("Cancel")).clicked() {
                        cancel_requested = true;
                    }
                });
            });
        if cancel_requested {
            self.viewer.export_open = false;
        }
        if save_requested {
            self.start_export_dialog(item);
        }
        let _ = format;
    }
}

// ---------------------------------------------------------------------------------------------
// Viewer canvas: zoom-to-cursor, pan, crop overlay, LIVE pill and animation controls
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum AnimButton {
    Prev,
    PlayPause,
    Next,
}

impl GalleryApp {
    fn show_canvas(&mut self, ui: &mut Ui, ctx: &egui::Context, item: &MediaItem) {
        let (canvas_rect, canvas_resp) = ui.allocate_exact_size(ui.available_size(), Sense::click_and_drag());
        let painter = ui.painter_at(canvas_rect);
        painter.rect_filled(canvas_rect, 0.0, VIEWER_BG);
        if canvas_rect.width() < 24.0 || canvas_rect.height() < 24.0 {
            return;
        }

        if self.viewer.loading {
            if self.viewer.preview_src.is_some() {
                // RAW fast path: embedded preview is on screen while the full sensor develops.
                self.sync_viewer_texture(ctx);
                if let (Some(tex_id), [tw, th]) = (
                    self.viewer.main_tex.as_ref().map(|t| t.id()),
                    self.viewer.main_tex_size,
                ) {
                    if tw > 0 && th > 0 {
                        let fit_scale = ((canvas_rect.width() * 0.94) / tw as f32)
                            .min((canvas_rect.height() * 0.94) / th as f32)
                            .max(0.0001);
                        let img_rect = Rect::from_center_size(
                            canvas_rect.center(),
                            Vec2::new(tw as f32 * fit_scale, th as f32 * fit_scale),
                        );
                        painter.rect_filled(
                            img_rect.translate(Vec2::new(0.0, 12.0)).expand(10.0),
                            CornerRadius::same(4),
                            Color32::from_black_alpha(55),
                        );
                        paint_clipped_image(&painter, tex_id, img_rect, canvas_rect, Color32::WHITE);
                        let chip = Rect::from_min_size(
                            pos2(canvas_rect.right() - 16.0 - 268.0, canvas_rect.top() + 16.0),
                            Vec2::new(268.0, 34.0),
                        );
                        painter.rect(
                            chip,
                            CornerRadius::same(17),
                            Color32::from_rgba_unmultiplied(15, 16, 21, 225),
                            Stroke::new(1.0_f32, Color32::from_white_alpha(50)),
                            StrokeKind::Inside,
                        );
                        let pulse = 0.55 + 0.45 * (ctx.input(|i| i.time) as f32 * 5.0).sin().abs();
                        painter.circle_filled(
                            pos2(chip.left() + 19.0, chip.center().y),
                            4.5,
                            Color32::from_rgba_unmultiplied(255, 196, 92, (pulse * 255.0) as u8),
                        );
                        painter.text(
                            pos2(chip.left() + 32.0, chip.center().y),
                            Align2::LEFT_CENTER,
                            "Developing full RAW sensor data…",
                            FontId::proportional(12.0),
                            TEXT_LIGHT,
                        );
                        ctx.request_repaint_after(Duration::from_millis(80));
                    }
                }
            } else {
                self.paint_loading_overlay(ui, canvas_rect, item);
            }
            return;
        }
        if let Some(err) = self.viewer.error.clone() {
            if self.paint_error_overlay(ui, canvas_rect, &err, item) {
                self.close_viewer(ctx);
            }
            return;
        }

        // Advance animations first (may change the frame index), then make sure textures are current.
        self.advance_animation(ctx);
        self.sync_viewer_texture(ctx);
        let is_anim = self.viewer.animation.is_some();
        let anim_controls = if is_anim {
            Some(anim_controls_layout(canvas_rect))
        } else {
            None
        };

        // Animation transport buttons sit on top of the canvas.
        let mut anim_clicked: Option<AnimButton> = None;
        if let Some(layout) = &anim_controls {
            let prev = ui.interact(layout.prev, ui.id().with("anim_prev"), Sense::click());
            let play = ui.interact(layout.play, ui.id().with("anim_play"), Sense::click());
            let next = ui.interact(layout.next, ui.id().with("anim_next"), Sense::click());
            if prev.clicked() {
                anim_clicked = Some(AnimButton::Prev);
            } else if play.clicked() {
                anim_clicked = Some(AnimButton::PlayPause);
            } else if next.clicked() {
                anim_clicked = Some(AnimButton::Next);
            }
            for r in [&prev, &play, &next] {
                if r.hovered() {
                    ctx.set_cursor_icon(CursorIcon::PointingHand);
                }
            }
            let _ = prev.clone().on_hover_text("Previous frame");
            let _ = play.clone().on_hover_text("Play / pause (Space)");
            let _ = next.clone().on_hover_text("Next frame");
        }
        if let Some(btn) = anim_clicked {
            match btn {
                AnimButton::Prev => self.step_animation_frame(-1),
                AnimButton::Next => self.step_animation_frame(1),
                AnimButton::PlayPause => self.toggle_anim_play(),
            }
            self.sync_viewer_texture(ctx);
        }

        let Some(tex_id) = self.viewer.main_tex.as_ref().map(|t| t.id()) else {
            self.paint_loading_overlay(ui, canvas_rect, item);
            return;
        };
        let [tw, th] = self.viewer.main_tex_size;
        if tw == 0 || th == 0 {
            return;
        }
        let base_aspect = tw as f32 / th as f32;
        let fit_scale = ((canvas_rect.width() * 0.94) / tw as f32)
            .min((canvas_rect.height() * 0.94) / th as f32)
            .max(0.0001);
        let fit_size = Vec2::new(tw as f32 * fit_scale, th as f32 * fit_scale);

        // LIVE pill geometry (shown for Live Photos outside crop mode, even if edits are active).
        let show_live_pill = item.live.is_some() && !is_anim && !self.viewer.crop_mode;
        let pill_rect = if show_live_pill {
            Some(Rect::from_min_size(
                canvas_rect.min + Vec2::new(18.0, 18.0),
                Vec2::new(102.0, 34.0),
            ))
        } else {
            None
        };
        let pill_resp = pill_rect.map(|r| ui.interact(r, ui.id().with("live_pill"), Sense::click()));
        let pill_hovered = pill_resp
            .as_ref()
            .map(|r| r.hovered() || r.is_pointer_button_down_on())
            .unwrap_or(false);
        let pill_clicked = pill_resp.as_ref().map(|r| r.clicked()).unwrap_or(false);
        let live_playable = item.live.is_some()
            && !is_anim
            && self.viewer.edit.is_identity()
            && !self.viewer.crop_mode;
        if pill_clicked {
            if live_playable {
                self.viewer.live_pinned = !self.viewer.live_pinned;
            } else if !self.viewer.edit.is_identity() {
                self.set_toast("Reset edits to play this Live Photo", false);
            }
        }
        let over_ui = ctx
            .input(|i| i.pointer.hover_pos())
            .map(|p| {
                pill_rect.map(|r| r.contains(p)).unwrap_or(false)
                    || anim_controls
                        .as_ref()
                        .map(|c| c.bar.contains(p))
                        .unwrap_or(false)
            })
            .unwrap_or(false);

        // ---- Pointer interactions ----
        if !self.viewer.crop_mode {
            // Mouse-wheel / pinch zoom anchored at the cursor.
            if !over_ui {
                if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                    if canvas_rect.contains(pos) {
                        let (scroll_y, pinch) = ctx.input(|i| (i.raw_scroll_delta.y, i.zoom_delta()));
                        let mut factor = 1.0_f32;
                        if scroll_y.abs() > 0.01 {
                            factor *= (scroll_y * 0.0015).exp();
                        }
                        if (pinch - 1.0).abs() > 0.001 {
                            factor *= pinch;
                        }
                        if (factor - 1.0).abs() > 1e-4 {
                            zoom_viewer_at(&mut self.viewer, canvas_rect, fit_size, pos, factor);
                        }
                    }
                }
            }
            // Click-drag pan.
            if canvas_resp.dragged_by(PointerButton::Primary) && !over_ui {
                self.viewer.pan += canvas_resp.drag_delta();
            }
            if !over_ui {
                clamp_viewer_pan(&mut self.viewer, canvas_rect, fit_size);
            }
            // Double-click resets to fit.
            if canvas_resp.double_clicked() && !over_ui {
                self.viewer.zoom = 1.0;
                self.viewer.pan = Vec2::ZERO;
            }
            let zoomed = self.viewer.zoom > 1.001;
            if zoomed && !over_ui && !pill_hovered && canvas_resp.hovered() {
                let icon = if ctx.input(|i| i.pointer.primary_down()) {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                };
                ctx.set_cursor_icon(icon);
            }
        } else {
            self.handle_crop_interaction(ctx, canvas_rect, fit_size);
        }

        let (eff_zoom, eff_pan) = if self.viewer.crop_mode {
            (1.0, Vec2::ZERO)
        } else {
            (self.viewer.zoom, self.viewer.pan)
        };
        let img_rect = Rect::from_center_size(canvas_rect.center() + eff_pan, fit_size * eff_zoom);

        // ---- Live Photo playback state machine ----
        let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.1);
        let want_live = live_playable && (pill_hovered || self.viewer.live_pinned);
        let live_arg = if item.live.is_some() && !is_anim {
            item.live.clone()
        } else {
            None
        };
        let live_repaint =
            self.viewer
                .live_player
                .update(dt, want_live, live_arg.as_ref(), base_aspect);
        if live_repaint {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        self.sync_live_texture(ctx);

        // ---- Paint: still / frame, then live overlay ----
        painter.rect_filled(
            img_rect.translate(Vec2::new(0.0, 12.0)).expand(10.0),
            CornerRadius::same(4),
            Color32::from_black_alpha(55),
        );
        paint_clipped_image(&painter, tex_id, img_rect, canvas_rect, Color32::WHITE);

        let opacity = self.viewer.live_player.opacity();
        if opacity > 0.001 {
            if let Some(live_tex) = &self.viewer.live_tex {
                let alpha = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                paint_clipped_image(
                    &painter,
                    live_tex.id(),
                    img_rect,
                    canvas_rect,
                    Color32::from_white_alpha(alpha),
                );
            }
        }

        // ---- Paint: crop overlay / animation controls ----
        if self.viewer.crop_mode {
            self.paint_crop_overlay(&painter, img_rect, canvas_rect);
        } else if let (Some(layout), Some(anim)) = (&anim_controls, &self.viewer.animation) {
            paint_anim_controls(
                ui,
                &painter,
                layout,
                anim,
                self.viewer.anim_index,
                self.viewer.anim_playing,
            );
        }

        // ---- Paint: LIVE pill + errors ----
        if let Some(pr) = pill_rect {
            let playing = want_live && opacity > 0.05;
            let pulse = ctx.input(|i| i.time) as f32;
            paint_live_pill(
                &painter,
                pr,
                live_playable,
                pill_hovered,
                self.viewer.live_pinned,
                playing,
                pulse,
            );
            if let Some(resp) = &pill_resp {
                let tip = if live_playable {
                    "Hover or hold to play the Live Photo · click to pin"
                } else {
                    "Reset edits to play this Live Photo"
                };
                let _ = resp.clone().on_hover_text(tip);
            }
            if let Some(err) = self.viewer.live_player.error() {
                paint_live_error(&painter, pr, err, canvas_rect);
            }
        }

        // ---- Paint: zoom chip + hints ----
        if !self.viewer.crop_mode {
            let pct = (self.viewer.zoom * 100.0).round() as i32;
            let chip = Rect::from_min_size(
                canvas_rect.right_bottom() - Vec2::new(16.0 + 58.0, 16.0 + 26.0),
                Vec2::new(58.0, 26.0),
            );
            painter.rect_filled(chip, CornerRadius::same(8), Color32::from_rgba_unmultiplied(14, 15, 20, 185));
            painter.text(
                chip.center(),
                Align2::CENTER_CENTER,
                format!("{pct}%"),
                FontId::proportional(11.5),
                TEXT_LIGHT,
            );
            if (self.viewer.zoom - 1.0).abs() < 0.01 && !is_anim && canvas_rect.width() > 560.0 {
                painter.text(
                    pos2(canvas_rect.left() + 18.0, canvas_rect.bottom() - 22.0),
                    Align2::LEFT_CENTER,
                    "Scroll to zoom · drag to pan · double-click to reset",
                    FontId::proportional(11.0),
                    Color32::from_white_alpha(110),
                );
            }
        }
    }

    fn handle_crop_interaction(&mut self, ctx: &egui::Context, canvas_rect: Rect, fit_size: Vec2) {
        let base_rect = Rect::from_center_size(canvas_rect.center(), fit_size);
        let crop_rect = crop_rect_of(base_rect, &self.viewer.edit.crop);
        let (down, pressed, hover_pos, delta) = ctx.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.primary_pressed(),
                i.pointer.hover_pos(),
                i.pointer.delta(),
            )
        });
        if pressed {
            if let Some(pos) = hover_pos {
                if let Some(kind) = crop_hit_test(pos, crop_rect) {
                    self.viewer.crop_drag = Some(kind);
                }
            }
        }
        if let Some(kind) = self.viewer.crop_drag {
            if down {
                let dx = delta.x / base_rect.width().max(1.0);
                let dy = delta.y / base_rect.height().max(1.0);
                let min_w = (24.0 / base_rect.width().max(1.0)).clamp(0.02, 0.4);
                let min_h = (24.0 / base_rect.height().max(1.0)).clamp(0.02, 0.4);
                if dx != 0.0 || dy != 0.0 {
                    drag_crop(&mut self.viewer.edit.crop, kind, dx, dy, min_w, min_h);
                }
                ctx.set_cursor_icon(crop_cursor(kind, true));
            } else {
                self.viewer.crop_drag = None;
            }
        } else if let Some(pos) = hover_pos {
            if let Some(kind) = crop_hit_test(pos, crop_rect) {
                ctx.set_cursor_icon(crop_cursor(kind, false));
            }
        }
    }

    fn paint_crop_overlay(&self, painter: &egui::Painter, img_rect: Rect, canvas_rect: Rect) {
        let crop_rect = crop_rect_of(img_rect, &self.viewer.edit.crop);
        let dim = Color32::from_rgba_unmultiplied(6, 8, 12, 165);
        // Dim the four regions around the crop rectangle.
        let regions = [
            Rect::from_min_max(img_rect.min, pos2(img_rect.right(), crop_rect.top())),
            Rect::from_min_max(pos2(img_rect.left(), crop_rect.bottom()), img_rect.max),
            Rect::from_min_max(pos2(img_rect.left(), crop_rect.top()), pos2(crop_rect.left(), crop_rect.bottom())),
            Rect::from_min_max(pos2(crop_rect.right(), crop_rect.top()), pos2(img_rect.right(), crop_rect.bottom())),
        ];
        for r in regions {
            let r = r.intersect(canvas_rect);
            if r.is_positive() {
                painter.rect_filled(r, 0.0, dim);
            }
        }
        // Rule-of-thirds grid inside the crop frame.
        let guide = Color32::from_white_alpha(70);
        for i in 1..3 {
            let t = i as f32 / 3.0;
            let x = crop_rect.left() + crop_rect.width() * t;
            let y = crop_rect.top() + crop_rect.height() * t;
            painter.line_segment([pos2(x, crop_rect.top()), pos2(x, crop_rect.bottom())], Stroke::new(1.0_f32, guide));
            painter.line_segment([pos2(crop_rect.left(), y), pos2(crop_rect.right(), y)], Stroke::new(1.0_f32, guide));
        }
        painter.rect_stroke(crop_rect, 0.0, Stroke::new(2.0_f32, Color32::WHITE), StrokeKind::Outside);
        // Eight handles: 4 corners + 4 edge midpoints.
        let mut handles = vec![
            crop_rect.left_top(),
            crop_rect.right_top(),
            crop_rect.left_bottom(),
            crop_rect.right_bottom(),
        ];
        handles.push(pos2(crop_rect.center().x, crop_rect.top()));
        handles.push(pos2(crop_rect.center().x, crop_rect.bottom()));
        handles.push(pos2(crop_rect.left(), crop_rect.center().y));
        handles.push(pos2(crop_rect.right(), crop_rect.center().y));
        let handle_painter = painter.with_clip_rect(canvas_rect);
        for p in handles {
            let hr = Rect::from_center_size(p, Vec2::new(11.0, 11.0));
            handle_painter.rect(
                hr,
                CornerRadius::same(2),
                Color32::WHITE,
                Stroke::new(1.0_f32, Color32::from_black_alpha(150)),
                StrokeKind::Inside,
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Shared widgets and painting helpers
// ---------------------------------------------------------------------------------------------

fn primary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_owned()).size(13.0).strong().color(Color32::WHITE))
        .fill(ACCENT)
        .stroke(Stroke::NONE)
        .corner_radius(9)
}

/// Context-aware button: uses the active (light or dark) widget colours.
fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_owned()).size(13.0)).corner_radius(9)
}

fn toggle_button(text: &str, active: bool) -> egui::Button<'static> {
    let button = egui::Button::new(
        RichText::new(text.to_owned())
            .size(13.0)
            .color(if active { Color32::WHITE } else { Color32::from_rgb(224, 228, 238) }),
    )
    .corner_radius(9);
    if active {
        button
            .fill(Color32::from_rgb(0, 98, 184))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(96, 176, 240)))
    } else {
        button
            .fill(Color32::from_rgb(31, 33, 42))
            .stroke(Stroke::new(1.0_f32, BORDER_DARK))
    }
}

fn dark_button(text: &str, fill: Color32, color: Color32) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_owned()).size(13.0).color(color))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, BORDER_DARK))
        .corner_radius(9)
}

fn edit_section_title(ui: &mut Ui, title: &str) {
    ui.label(
        RichText::new(title.to_uppercase())
            .size(10.5)
            .strong()
            .color(ACCENT_LIGHT),
    );
}

/// Cover-crop UV rectangle so an image fills a tile of `target_aspect` without distortion.
fn cover_uv(tex_w: f32, tex_h: f32, target_aspect: f32) -> Rect {
    let tex_w = tex_w.max(1.0);
    let tex_h = tex_h.max(1.0);
    let target_aspect = if target_aspect.is_finite() && target_aspect > 0.01 {
        target_aspect
    } else {
        1.0
    };
    let img_aspect = tex_w / tex_h;
    if img_aspect > target_aspect {
        let visible = target_aspect / img_aspect;
        let margin = (1.0 - visible) * 0.5;
        Rect::from_min_max(pos2(margin, 0.0), pos2(1.0 - margin, 1.0))
    } else {
        let visible = img_aspect / target_aspect;
        let margin = (1.0 - visible) * 0.5;
        Rect::from_min_max(pos2(0.0, margin), pos2(1.0, 1.0 - margin))
    }
}

/// Draw a texture into `img_rect`, clipped to `clip_rect`, with a tint/alpha.
fn paint_clipped_image(
    painter: &egui::Painter,
    tex_id: egui::TextureId,
    img_rect: Rect,
    clip_rect: Rect,
    tint: Color32,
) {
    let vis = img_rect.intersect(clip_rect);
    if !vis.is_positive() || img_rect.width() <= 0.0 || img_rect.height() <= 0.0 {
        return;
    }
    let inv_w = 1.0 / img_rect.width();
    let inv_h = 1.0 / img_rect.height();
    let uv = Rect::from_min_max(
        pos2((vis.left() - img_rect.left()) * inv_w, (vis.top() - img_rect.top()) * inv_h),
        pos2(
            (vis.right() - img_rect.left()) * inv_w,
            (vis.bottom() - img_rect.top()) * inv_h,
        ),
    );
    painter.image(tex_id, vis, uv, tint);
}

fn paint_photo_glyph(ui: &Ui, rect: Rect, color: Color32) {
    let painter = ui.painter_at(rect);
    let frame = Rect::from_center_size(rect.center(), Vec2::new(40.0, 32.0));
    painter.rect_stroke(
        frame,
        CornerRadius::same(5),
        Stroke::new(2.0_f32, color),
        StrokeKind::Inside,
    );
    painter.circle_filled(
        pos2(
            frame.left() + frame.width() * 0.28,
            frame.top() + frame.height() * 0.30,
        ),
        3.0,
        color,
    );
    let pts = [
        pos2(frame.left() + 5.0, frame.bottom() - 5.0),
        pos2(frame.left() + frame.width() * 0.42, frame.top() + frame.height() * 0.52),
        pos2(frame.left() + frame.width() * 0.60, frame.bottom() - 5.0),
        pos2(frame.left() + frame.width() * 0.74, frame.top() + frame.height() * 0.58),
        pos2(frame.right() - 5.0, frame.bottom() - 5.0),
    ];
    for pair in pts.windows(2) {
        painter.line_segment([pair[0], pair[1]], Stroke::new(2.0_f32, color));
    }
}

fn ffmpeg_status_widget(ui: &mut Ui, ctx: &egui::Context, status: &FfmpegStatus, dark: bool) {
    let text_color = if dark { TEXT_MUTED } else { TEXT_SUBTLE };
    match status {
        FfmpegStatus::Ready => {}
        FfmpegStatus::Checking => {
            ui.add(egui::Spinner::new().size(11.0).color(ACCENT));
            ui.label(
                RichText::new("Preparing FFmpeg sidecar for HEIC, AVIF, JXL and Live Photos…")
                    .size(11.5)
                    .color(text_color),
            );
        }
        FfmpegStatus::Downloading { downloaded, total } => {
            ui.add(egui::Spinner::new().size(11.0).color(ACCENT));
            let label = if *total > 0 {
                format!(
                    "Downloading FFmpeg {:.1} / {:.1} MB",
                    *downloaded as f64 / 1_048_576.0,
                    *total as f64 / 1_048_576.0
                )
            } else {
                format!("Downloading FFmpeg {:.1} MB", *downloaded as f64 / 1_048_576.0)
            };
            ui.label(RichText::new(label).size(11.5).color(text_color));
            if *total > 0 {
                let ratio = (*downloaded as f32 / *total as f32).clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(ratio)
                        .desired_width(120.0)
                        .desired_height(5.0)
                        .fill(ACCENT),
                );
            }
        }
        FfmpegStatus::Failed(err) => {
            let resp = ui.label(
                RichText::new("FFmpeg unavailable · HEIC, AVIF, JXL and Live video are disabled")
                    .size(11.5)
                    .color(BAD_RED),
            );
            let _ = resp.on_hover_text(err);
        }
    }
    let _ = ctx;
}

// ---------------------------------------------------------------------------------------------
// Canvas math: zoom-to-cursor, pan clamping, crop handles
// ---------------------------------------------------------------------------------------------

fn clamp_viewer_pan(viewer: &mut ViewerState, canvas_rect: Rect, fit_size: Vec2) {
    let disp = fit_size * viewer.zoom;
    // While the image is smaller than the canvas it may still slide inside it (this keeps
    // zoom-to-cursor anchored); once larger, panning stops at the image edges.
    let limit_x = (canvas_rect.width() - disp.x).abs() * 0.5;
    let limit_y = (canvas_rect.height() - disp.y).abs() * 0.5;
    viewer.pan.x = viewer.pan.x.clamp(-limit_x, limit_x);
    viewer.pan.y = viewer.pan.y.clamp(-limit_y, limit_y);
}

/// Multiply the zoom by `factor` while keeping the image point under `cursor` fixed.
fn zoom_viewer_at(viewer: &mut ViewerState, canvas_rect: Rect, fit_size: Vec2, cursor: Pos2, factor: f32) {
    let old_zoom = viewer.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
    let new_zoom = (old_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    if (new_zoom - old_zoom).abs() < 1e-5 {
        viewer.zoom = new_zoom;
        return;
    }
    let offset = cursor - canvas_rect.center();
    let ratio = new_zoom / old_zoom;
    // Image-space point under the cursor: p = (offset - pan) / old_zoom.
    // After zooming we want `offset = pan' + p * new_zoom`, hence pan' = offset - (offset - pan) * ratio.
    let new_pan = offset - (offset - viewer.pan) * ratio;
    viewer.zoom = new_zoom;
    viewer.pan = new_pan;
    clamp_viewer_pan(viewer, canvas_rect, fit_size);
}

fn crop_rect_of(base_rect: Rect, crop: &[f32; 4]) -> Rect {
    let c = sanitize_crop(crop);
    let min = pos2(
        base_rect.left() + c[0] * base_rect.width(),
        base_rect.top() + c[1] * base_rect.height(),
    );
    let max = pos2(
        base_rect.left() + (c[0] + c[2]) * base_rect.width(),
        base_rect.top() + (c[1] + c[3]) * base_rect.height(),
    );
    Rect::from_min_max(min, max)
}

fn crop_hit_test(pos: Pos2, crop_rect: Rect) -> Option<CropDrag> {
    let corner_tol = 15.0_f32;
    let corners = [
        (CropDrag::TopLeft, crop_rect.left_top()),
        (CropDrag::TopRight, crop_rect.right_top()),
        (CropDrag::BottomLeft, crop_rect.left_bottom()),
        (CropDrag::BottomRight, crop_rect.right_bottom()),
    ];
    for (kind, corner) in corners {
        if (pos - corner).length() <= corner_tol {
            return Some(kind);
        }
    }
    let edge_tol = 10.0_f32;
    let within_y = pos.y >= crop_rect.top() - edge_tol && pos.y <= crop_rect.bottom() + edge_tol;
    let within_x = pos.x >= crop_rect.left() - edge_tol && pos.x <= crop_rect.right() + edge_tol;
    if within_y && (pos.x - crop_rect.left()).abs() <= edge_tol {
        return Some(CropDrag::Left);
    }
    if within_y && (pos.x - crop_rect.right()).abs() <= edge_tol {
        return Some(CropDrag::Right);
    }
    if within_x && (pos.y - crop_rect.top()).abs() <= edge_tol {
        return Some(CropDrag::Top);
    }
    if within_x && (pos.y - crop_rect.bottom()).abs() <= edge_tol {
        return Some(CropDrag::Bottom);
    }
    if crop_rect.contains(pos) {
        return Some(CropDrag::Move);
    }
    None
}

fn crop_cursor(kind: CropDrag, dragging: bool) -> CursorIcon {
    match kind {
        CropDrag::Move => {
            if dragging {
                CursorIcon::Grabbing
            } else {
                CursorIcon::Grab
            }
        }
        CropDrag::Left | CropDrag::Right => CursorIcon::ResizeHorizontal,
        CropDrag::Top | CropDrag::Bottom => CursorIcon::ResizeVertical,
        CropDrag::TopLeft | CropDrag::BottomRight => CursorIcon::ResizeNwSe,
        CropDrag::TopRight | CropDrag::BottomLeft => CursorIcon::ResizeNeSw,
    }
}

/// Resize / move a normalized crop rectangle by a normalized pointer delta.
fn drag_crop(crop: &mut [f32; 4], kind: CropDrag, dx: f32, dy: f32, min_w: f32, min_h: f32) {
    let mut x = crop[0];
    let mut y = crop[1];
    let mut w = crop[2];
    let mut h = crop[3];
    match kind {
        CropDrag::Move => {
            x = (x + dx).clamp(0.0, (1.0 - w).max(0.0));
            y = (y + dy).clamp(0.0, (1.0 - h).max(0.0));
        }
        CropDrag::Left => {
            let right = x + w;
            x = (x + dx).clamp(0.0, (right - min_w).max(0.0));
            w = right - x;
        }
        CropDrag::Right => {
            let right = (x + w + dx).clamp((x + min_w).min(1.0), 1.0);
            w = right - x;
        }
        CropDrag::Top => {
            let bottom = y + h;
            y = (y + dy).clamp(0.0, (bottom - min_h).max(0.0));
            h = bottom - y;
        }
        CropDrag::Bottom => {
            let bottom = (y + h + dy).clamp((y + min_h).min(1.0), 1.0);
            h = bottom - y;
        }
        CropDrag::TopLeft => {
            let right = x + w;
            let bottom = y + h;
            x = (x + dx).clamp(0.0, (right - min_w).max(0.0));
            y = (y + dy).clamp(0.0, (bottom - min_h).max(0.0));
            w = right - x;
            h = bottom - y;
        }
        CropDrag::TopRight => {
            let bottom = y + h;
            let right = (x + w + dx).clamp((x + min_w).min(1.0), 1.0);
            y = (y + dy).clamp(0.0, (bottom - min_h).max(0.0));
            w = right - x;
            h = bottom - y;
        }
        CropDrag::BottomLeft => {
            let right = x + w;
            let bottom = (y + h + dy).clamp((y + min_h).min(1.0), 1.0);
            x = (x + dx).clamp(0.0, (right - min_w).max(0.0));
            w = right - x;
            h = bottom - y;
        }
        CropDrag::BottomRight => {
            let right = (x + w + dx).clamp((x + min_w).min(1.0), 1.0);
            let bottom = (y + h + dy).clamp((y + min_h).min(1.0), 1.0);
            w = right - x;
            h = bottom - y;
        }
    }
    *crop = [x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), w.clamp(0.001, 1.0), h.clamp(0.001, 1.0)];
}

// ---------------------------------------------------------------------------------------------
// Animation transport overlay
// ---------------------------------------------------------------------------------------------

struct AnimControls {
    bar: Rect,
    prev: Rect,
    play: Rect,
    next: Rect,
}

fn anim_controls_layout(canvas: Rect) -> AnimControls {
    let bar_w = 322.0_f32.min((canvas.width() - 24.0).max(140.0));
    let bar_h = 46.0_f32;
    let cx = canvas.center().x;
    let top = (canvas.bottom() - 22.0 - bar_h).max(canvas.top() + 8.0);
    let bar = Rect::from_min_size(pos2(cx - bar_w * 0.5, top), Vec2::new(bar_w, bar_h));
    let cy = bar.center().y;
    let button = |x_off: f32| Rect::from_center_size(pos2(bar.left() + x_off, cy), Vec2::new(32.0, 32.0));
    AnimControls {
        bar,
        prev: button(26.0),
        play: button(68.0),
        next: button(110.0),
    }
}

fn paint_anim_controls(
    ui: &Ui,
    painter: &egui::Painter,
    layout: &AnimControls,
    anim: &Animation,
    index: usize,
    playing: bool,
) {
    let n = anim.frames.len();
    if n == 0 {
        return;
    }
    let idx = index.min(n - 1);
    let bar_painter = painter.with_clip_rect(layout.bar.intersect(ui.clip_rect()));
    bar_painter.rect(
        layout.bar,
        CornerRadius::same(23),
        Color32::from_rgba_unmultiplied(15, 16, 21, 232),
        Stroke::new(1.0_f32, Color32::from_white_alpha(34)),
        StrokeKind::Inside,
    );
    // Hover rings behind the transport buttons.
    let hover = ui.ctx().input(|i| i.pointer.hover_pos());
    for (rect, _) in [
        (layout.prev, 0),
        (layout.play, 1),
        (layout.next, 2),
    ] {
        if hover.map(|p| rect.contains(p)).unwrap_or(false) {
            bar_painter.circle_filled(rect.center(), 15.0, Color32::from_white_alpha(24));
        }
    }
    let icon = Color32::from_rgb(228, 232, 242);
    // Previous frame: bar + left triangle.
    let c = layout.prev.center();
    bar_painter.rect_filled(
        Rect::from_center_size(pos2(c.x - 7.5, c.y), Vec2::new(2.6, 13.0)),
        CornerRadius::same(1),
        icon,
    );
    bar_painter.add(Shape::convex_polygon(
        vec![
            pos2(c.x + 7.5, c.y - 6.5),
            pos2(c.x + 7.5, c.y + 6.5),
            pos2(c.x - 4.5, c.y),
        ],
        icon,
        Stroke::NONE,
    ));
    // Next frame: right triangle + bar.
    let c = layout.next.center();
    bar_painter.rect_filled(
        Rect::from_center_size(pos2(c.x + 7.5, c.y), Vec2::new(2.6, 13.0)),
        CornerRadius::same(1),
        icon,
    );
    bar_painter.add(Shape::convex_polygon(
        vec![
            pos2(c.x - 7.5, c.y - 6.5),
            pos2(c.x - 7.5, c.y + 6.5),
            pos2(c.x + 4.5, c.y),
        ],
        icon,
        Stroke::NONE,
    ));
    // Play / pause.
    let c = layout.play.center();
    if playing {
        for dx in [-4.0_f32, 1.4] {
            bar_painter.rect_filled(
                Rect::from_min_size(pos2(c.x + dx, c.y - 7.0), Vec2::new(3.6, 14.0)),
                CornerRadius::same(1),
                ACCENT_LIGHT,
            );
        }
    } else {
        bar_painter.add(Shape::convex_polygon(
            vec![
                pos2(c.x - 4.0, c.y - 7.5),
                pos2(c.x + 8.0, c.y),
                pos2(c.x - 4.0, c.y + 7.5),
            ],
            ACCENT_LIGHT,
            Stroke::NONE,
        ));
    }
    // Text: frame index and timing.
    let text_x = layout.bar.left() + 138.0;
    if text_x + 60.0 < layout.bar.right() {
        bar_painter.text(
            pos2(text_x, layout.bar.center().y - 7.0),
            Align2::LEFT_CENTER,
            format!("Frame {} / {}", idx + 1, n),
            FontId::proportional(12.5),
            TEXT_LIGHT,
        );
        let delay = anim.frames[idx].effective_delay_ms();
        let total: u64 = anim
            .frames
            .iter()
            .map(|f| f.effective_delay_ms() as u64)
            .sum();
        bar_painter.text(
            pos2(text_x, layout.bar.center().y + 8.0),
            Align2::LEFT_CENTER,
            format!("{} ms · {:.2} s total", delay, total as f64 / 1000.0),
            FontId::proportional(10.0),
            TEXT_MUTED,
        );
    }
}

// ---------------------------------------------------------------------------------------------
// LIVE pill, error chip and centered loading / error overlays
// ---------------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn paint_live_pill(
    painter: &egui::Painter,
    rect: Rect,
    playable: bool,
    hovered: bool,
    pinned: bool,
    playing: bool,
    pulse_time: f32,
) {
    let active = playable && (hovered || pinned);
    let fill = if active {
        Color32::from_rgb(246, 248, 251)
    } else {
        Color32::from_rgba_unmultiplied(15, 16, 21, 215)
    };
    let text_color = if active {
        Color32::from_rgb(18, 20, 26)
    } else if playable {
        Color32::WHITE
    } else {
        Color32::from_rgb(176, 180, 192)
    };
    let stroke = if active {
        Stroke::new(1.0_f32, Color32::WHITE)
    } else {
        Stroke::new(
            1.0_f32,
            Color32::from_white_alpha(if playable { 95 } else { 45 }),
        )
    };
    painter.rect(rect, CornerRadius::same(17), fill, stroke, StrokeKind::Inside);
    let dot = pos2(rect.left() + 20.0, rect.center().y);
    if playing {
        let t = (pulse_time * 2.1).fract();
        let radius = 5.0 + t * 6.5;
        let alpha = ((1.0 - t) * 160.0) as u8;
        painter.circle_stroke(
            dot,
            radius,
            Stroke::new(1.6_f32, Color32::from_rgba_unmultiplied(255, 84, 112, alpha)),
        );
    }
    let dot_color = if playable {
        LIVE_RED
    } else {
        Color32::from_rgb(128, 132, 146)
    };
    painter.circle_filled(dot, 4.5, dot_color);
    let label = if pinned && playable { "LIVE · ON" } else { "LIVE" };
    painter.text(
        pos2(rect.left() + 31.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        text_color,
    );
}

fn paint_live_error(painter: &egui::Painter, pill: Rect, error: &str, canvas: Rect) {
    let available = (canvas.right() - pill.left() - 16.0).max(120.0);
    let width = 380.0_f32.min(available);
    let rect = Rect::from_min_size(pos2(pill.left(), pill.bottom() + 8.0), Vec2::new(width, 30.0));
    painter.rect_filled(
        rect,
        CornerRadius::same(8),
        Color32::from_rgba_unmultiplied(62, 22, 28, 226),
    );
    let p = painter.with_clip_rect(rect.intersect(canvas));
    p.text(
        pos2(rect.left() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("Live Photo: {}", truncate_chars(error, 80)),
        FontId::proportional(11.5),
        Color32::from_rgb(255, 192, 198),
    );
}

impl GalleryApp {
    fn paint_loading_overlay(&self, ui: &mut Ui, canvas_rect: Rect, item: &MediaItem) {
        let is_raw = decoder::is_raw_extension(&item.ext);
        let is_sidecar = decoder::is_sidecar_extension(&item.ext);
        let area = Rect::from_center_size(
            canvas_rect.center(),
            Vec2::new(380.0_f32.min(canvas_rect.width() - 16.0), 150.0),
        );
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(area)
                .layout(Layout::top_down(Align::Center)),
            |ui| {
                apply_dark_visuals(ui);
                ui.add_space(10.0);
                ui.add(egui::Spinner::new().size(30.0).color(ACCENT_LIGHT));
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Decoding {}", truncate_chars(&item.name, 38)))
                        .size(14.0)
                        .strong()
                        .color(TEXT_LIGHT),
                );
                ui.add_space(2.0);
                let sub = if is_raw {
                    "Developing full RAW sensor data…"
                } else if is_sidecar {
                    "Reading through the FFmpeg sidecar…"
                } else if item.live.is_some() {
                    "Reading pixels and Live Photo data…"
                } else {
                    "Reading pixels and metadata…"
                };
                ui.label(RichText::new(sub).size(11.5).color(TEXT_MUTED));
            },
        );
    }

    /// Returns true when the user asked to go back to the gallery.
    fn paint_error_overlay(
        &mut self,
        ui: &mut Ui,
        canvas_rect: Rect,
        error: &str,
        item: &MediaItem,
    ) -> bool {
        let mut back = false;
        let area = Rect::from_center_size(
            canvas_rect.center(),
            Vec2::new(560.0_f32.min(canvas_rect.width() - 20.0), 250.0),
        );
        ui.allocate_new_ui(
            egui::UiBuilder::new()
                .max_rect(area)
                .layout(Layout::top_down(Align::Center)),
            |ui| {
                apply_dark_visuals(ui);
                ui.add_space(10.0);
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(48.0, 48.0), Sense::hover());
                let p = ui.painter();
                p.circle_stroke(icon_rect.center(), 21.0, Stroke::new(2.2_f32, WARN_AMBER));
                p.text(
                    icon_rect.center() + Vec2::new(0.0, -1.0),
                    Align2::CENTER_CENTER,
                    "!",
                    FontId::proportional(24.0),
                    WARN_AMBER,
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new("Could not open this image")
                        .size(18.0)
                        .strong()
                        .color(TEXT_LIGHT),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(truncate_chars(&item.name, 48))
                        .size(11.5)
                        .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(truncate_chars(error, 280))
                            .size(12.5)
                            .color(Color32::from_rgb(255, 194, 200)),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                if ui.add(primary_button("Back to gallery")).clicked() {
                    back = true;
                }
            },
        );
        back
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel_field(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_fn(w, h, |x, y| {
            image::Rgba([(x * 10) as u8, (y * 10) as u8, 5, 255])
        })
    }

    #[test]
    fn identity_edit_keeps_pixels() {
        let src = pixel_field(4, 4);
        let out = apply_edits(&src, &QuickEdits::default());
        assert_eq!(out.dimensions(), (4, 4));
        assert_eq!(out.as_raw(), src.as_raw());
    }

    #[test]
    fn rotate_quarter_turn_clockwise_and_back() {
        let src = RgbaImage::from_fn(2, 1, |x, _| image::Rgba([x as u8 * 100, 0, 0, 255]));
        let edits = QuickEdits {
            rotation: 1,
            ..Default::default()
        };
        let out = apply_edits(&src, &edits);
        assert_eq!(out.dimensions(), (1, 2));
        assert_eq!(out.get_pixel(0, 0).0[0], 0);
        assert_eq!(out.get_pixel(0, 1).0[0], 100);
        let back = apply_edits(
            &out,
            &QuickEdits {
                rotation: 3,
                ..Default::default()
            },
        );
        assert_eq!(back.dimensions(), (2, 1));
        assert_eq!(back.as_raw(), src.as_raw());
    }

    #[test]
    fn crop_extracts_normalized_region() {
        let src = pixel_field(4, 4);
        let edits = QuickEdits {
            crop: [0.25, 0.25, 0.5, 0.5],
            ..Default::default()
        };
        let out = apply_edits(&src, &edits);
        assert_eq!(out.dimensions(), (2, 2));
        assert_eq!(out.get_pixel(0, 0).0, [10, 10, 5, 255]);
        assert_eq!(out.get_pixel(1, 1).0, [20, 20, 5, 255]);
        assert_eq!(edited_dimensions(4, 4, &edits), (2, 2));
        assert_eq!(edited_dimensions(200, 100, &QuickEdits { rotation: 1, ..edits }), (50, 100));
    }

    #[test]
    fn exposure_and_contrast_transform_luma_but_not_alpha() {
        let src = RgbaImage::from_pixel(1, 1, image::Rgba([128, 128, 128, 77]));
        let brighter = apply_edits(
            &src,
            &QuickEdits {
                exposure: 1.0,
                ..Default::default()
            },
        );
        assert!(brighter.get_pixel(0, 0).0[0] > 128);
        assert_eq!(brighter.get_pixel(0, 0).0[3], 77);

        let dark = RgbaImage::from_pixel(1, 1, image::Rgba([80, 80, 80, 255]));
        let mid = RgbaImage::from_pixel(1, 1, image::Rgba([200, 200, 200, 255]));
        let high_contrast = QuickEdits {
            contrast: 0.8,
            ..Default::default()
        };
        assert!(apply_edits(&dark, &high_contrast).get_pixel(0, 0).0[0] < 80);
        assert!(apply_edits(&mid, &high_contrast).get_pixel(0, 0).0[0] > 200);
    }

    #[test]
    fn crop_drag_respects_bounds_and_minimum_size() {
        let mut crop = [0.1, 0.1, 0.5, 0.5];
        drag_crop(&mut crop, CropDrag::Move, 5.0, -5.0, 0.05, 0.05);
        assert!((crop[0] - 0.5).abs() < 1e-5);
        assert!((crop[1] - 0.0).abs() < 1e-5);
        drag_crop(&mut crop, CropDrag::Right, -0.2, 0.0, 0.05, 0.05);
        assert!((crop[2] - 0.3).abs() < 1e-5);
        drag_crop(&mut crop, CropDrag::Left, 0.9, 0.0, 0.05, 0.05);
        assert!((crop[2] - 0.05).abs() < 1e-5);
        drag_crop(&mut crop, CropDrag::Bottom, 0.0, 0.2, 0.05, 0.05);
        assert!((crop[3] - 0.7).abs() < 1e-5);
    }

    #[test]
    fn cover_uv_crops_the_long_axis() {
        let uv = cover_uv(200.0, 100.0, 1.0);
        assert!((uv.min.x - 0.25).abs() < 1e-5);
        assert!((uv.max.x - 0.75).abs() < 1e-5);
        assert_eq!(uv.min.y, 0.0);
        let tall = cover_uv(100.0, 200.0, 1.0);
        assert!((tall.min.y - 0.25).abs() < 1e-5);
        assert!((tall.max.y - 0.75).abs() < 1e-5);
    }

    #[test]
    fn scan_folder_pairs_videos_and_skips_loose_ones() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("IMG_001.JPG"), b"not really a jpeg").unwrap();
        fs::write(dir.path().join("IMG_001.MOV"), b"video").unwrap();
        fs::write(dir.path().join("IMG_001.NEF"), b"raw").unwrap();
        fs::write(dir.path().join("IMG_002.png"), b"png").unwrap();
        fs::write(dir.path().join("notes.txt"), b"text").unwrap();
        fs::write(dir.path().join("VID_9.mp4"), b"video").unwrap();
        let items = scan_folder_sync(dir.path()).unwrap();
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(items.len(), 3, "unexpected items: {names:?}");
        let nef = items.iter().find(|i| i.name == "IMG_001.NEF").unwrap();
        match &nef.live.as_ref().expect("NEF should own the paired MOV").source {
            LiveSource::PairedVideo(video) => {
                assert_eq!(video.file_name().unwrap(), "IMG_001.MOV");
            }
            other => panic!("unexpected live source: {other:?}"),
        }
        let jpg = items.iter().find(|i| i.name == "IMG_001.JPG").unwrap();
        assert!(jpg.live.is_none(), "JPG must not duplicate the MOV owned by the RAW");
        let png = items.iter().find(|i| i.name == "IMG_002.png").unwrap();
        assert!(png.live.is_none());
    }

    #[test]
    fn hit_test_finds_handles_and_inside() {
        let crop = Rect::from_min_max(pos2(100.0, 100.0), pos2(300.0, 260.0));
        assert_eq!(crop_hit_test(pos2(102.0, 101.0), crop), Some(CropDrag::TopLeft));
        assert_eq!(crop_hit_test(pos2(200.0, 259.0), crop), Some(CropDrag::Bottom));
        assert_eq!(crop_hit_test(pos2(200.0, 180.0), crop), Some(CropDrag::Move));
        assert_eq!(crop_hit_test(pos2(60.0, 60.0), crop), None);
    }
}
