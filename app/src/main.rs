//! Mirrovex: mirror a USB iPhone (iOS 27+) in a window and play it with mouse and keyboard.
//!
//! Outside game mode the mouse is a finger (click = tap, drag = swipe). Game mode (toolbar button or
//! the profile's toggle key, default `` ` ``) captures the mouse: its motion drives the camera
//! finger and keys/buttons press the profile's touch points (see `mv-keymap`).

// Release builds on Windows are GUI apps: no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod decoder;
mod editor;
mod logbuf;

use std::sync::Arc;

use eframe::egui;

/// A system font with Vietnamese glyphs, put in front of egui's default font.
fn system_font() -> Option<Vec<u8>> {
    let candidates: &[&str] = if cfg!(windows) {
        &["C:\\Windows\\Fonts\\segoeui.ttf", "C:\\Windows\\Fonts\\arial.ttf"]
    } else if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/Supplemental/Arial.ttf", "/Library/Fonts/Arial Unicode.ttf"]
    } else {
        &["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"]
    };
    candidates.iter().find_map(|p| std::fs::read(p).ok())
}

fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(bytes) = system_font() {
        fonts.font_data.insert("system".into(), Arc::new(egui::FontData::from_owned(bytes)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().insert(0, "system".into());
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_visuals(egui::Visuals::dark());
    ctx.style_mut(|s| {
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
    });
}

fn main() -> eframe::Result<()> {
    let logs = logbuf::init();
    log::info!("Mirrovex {} starting", env!("CARGO_PKG_VERSION"));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Mirrovex")
            .with_app_id("dev.kryvanta.mirrovex")
            .with_inner_size([1100.0, 560.0])
            .with_min_inner_size([520.0, 320.0]),
        vsync: true,
        ..Default::default()
    };
    eframe::run_native(
        "Mirrovex",
        options,
        Box::new(move |cc| {
            setup_style(&cc.egui_ctx);
            Ok(Box::new(app::MirrovexApp::new(cc, logs)))
        }),
    )
}
