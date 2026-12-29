//! Lumina Photos — a Windows Photos style viewer with deep 3uViewer-style file inspection.
//!
//! Modules:
//! * `decoder`    — wide still / RAW / next-gen / animation decoding, EXIF auto-orientation, export
//! * `live_photo` — Live Photo folder pairing, Motion Photo extraction, ffmpeg + rodio playback
//! * `inspector`  — EXIF / XMP / MakerNotes / colour / animation / checksum analysis and sidebar
//! * `gallery`    — gallery grid, thumbnails + caches, viewer, quick edits, export, filmstrip

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod decoder;
mod gallery;
mod inspector;
mod live_photo;

use std::path::PathBuf;

use eframe::egui;

fn main() -> eframe::Result<()> {
    // Locate (or, if needed, download) the FFmpeg sidecar in the background. Nothing blocks startup.
    decoder::start_ffmpeg_bootstrap();

    // Optional path argument: `lumina-photos.exe [folder-or-file]`.
    let initial: Option<PathBuf> = std::env::args_os().nth(1).map(PathBuf::from);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Lumina Photos")
            .with_app_id("lumina.photos")
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([1000.0, 660.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Lumina Photos",
        options,
        Box::new(move |cc| {
            gallery::configure_egui(&cc.egui_ctx);
            Ok(Box::new(gallery::GalleryApp::new(cc, initial)))
        }),
    )
}
