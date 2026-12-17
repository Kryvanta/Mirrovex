//! Mirrovex: mirror a USB iPhone or Android phone in a window.
//!
//! Outside game mode the mouse is a finger (click = tap, drag = swipe). Game mode (toolbar button or
//! the profile's toggle key, default `` ` ``) captures the mouse: its motion drives the camera
//! finger and keys/buttons press the profile's touch points (see `mv-keymap`).

// Release builds on Windows are GUI apps: no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod android;
mod app;
mod audio;
mod continuity;
mod crash;
mod decoder;
mod editor;
mod gamepad;
mod logbuf;
mod recorder;
mod renderer;
mod update;

use std::sync::Arc;

use eframe::egui;

/// A system font with Vietnamese glyphs, put in front of egui's default font.
fn system_font() -> Option<Vec<u8>> {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\arial.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/System/Library/Fonts/Supplemental/Arial.ttf",
            "/Library/Fonts/Arial Unicode.ttf",
        ]
    } else {
        &["/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"]
    };
    candidates.iter().find_map(|p| std::fs::read(p).ok())
}

fn mono_font() -> Option<Vec<u8>> {
    if cfg!(windows) {
        std::fs::read("C:\\Windows\\Fonts\\consola.ttf").ok()
    } else if cfg!(target_os = "macos") {
        std::fs::read("/System/Library/Fonts/SFNSMono.ttf").ok()
    } else {
        None
    }
}

// Kryvanta Design System v1.0 tokens shared with Lunixis, Olyvexis, and iDesk.
pub const PAGE: egui::Color32 = egui::Color32::from_rgb(0x09, 0x0A, 0x0D);
const CARD: egui::Color32 = egui::Color32::from_rgb(0x12, 0x14, 0x1A);
pub const RAISED: egui::Color32 = egui::Color32::from_rgb(0x1B, 0x1E, 0x27);
const CONTROL: egui::Color32 = egui::Color32::from_rgb(0x25, 0x2A, 0x36);
pub const HAIRLINE: egui::Color32 = egui::Color32::from_rgb(0x2A, 0x30, 0x3E);
pub const GLASS_BG: egui::Color32 = egui::Color32::from_rgba_premultiplied(15, 17, 22, 0xD8);
pub const GLASS_BORDER: egui::Color32 =
    egui::Color32::from_rgba_premultiplied(0x24, 0x24, 0x24, 0x24);
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x0A, 0x84, 0xFF);
pub const ACCENT_LIGHT: egui::Color32 = egui::Color32::from_rgb(0x40, 0x9C, 0xFF);
pub const GOOD: egui::Color32 = egui::Color32::from_rgb(0x30, 0xD1, 0x58);
pub const WARN: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x9F, 0x0A);
pub const BAD: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x45, 0x3A);
pub const DIM: egui::Color32 = egui::Color32::from_rgb(0x9E, 0xA6, 0xB8);
/// Radius scale (points): small controls, sections/windows, cards.
pub const R_SMALL: u8 = 8;
const R_SECTION: u8 = 16;
pub const R_CARD: u8 = 22;

fn pure_dark() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = CARD;
    v.window_fill = CARD;
    v.extreme_bg_color = PAGE;
    v.faint_bg_color = RAISED;
    v.code_bg_color = RAISED;
    v.window_stroke = egui::Stroke::new(1.0_f32, HAIRLINE);
    v.window_corner_radius = egui::CornerRadius::same(R_SECTION);
    v.menu_corner_radius = egui::CornerRadius::same(R_SMALL);
    v.hyperlink_color = ACCENT_LIGHT;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    v.warn_fg_color = WARN;
    v.error_fg_color = BAD;
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = CARD;
    w.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, HAIRLINE);
    w.noninteractive.fg_stroke.color = DIM;
    for (state, fill) in [
        (&mut w.inactive, RAISED),
        (&mut w.hovered, CONTROL),
        (&mut w.active, ACCENT),
        (&mut w.open, CONTROL),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
    }
    for state in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        state.corner_radius = egui::CornerRadius::same(R_SMALL);
    }
    v
}

fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(bytes) = system_font() {
        fonts
            .font_data
            .insert("system".into(), Arc::new(egui::FontData::from_owned(bytes)));
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "system".into());
        if !cfg!(windows) {
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "system".into());
        }
    }
    if let Some(bytes) = mono_font() {
        fonts.font_data.insert(
            "system_mono".into(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "system_mono".into());
    }
    ctx.set_fonts(fonts);
    ctx.set_visuals(pure_dark());
    ctx.style_mut(|s| {
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
    });
}

fn main() -> eframe::Result<()> {
    let logs = logbuf::init();
    crash::install(logs.clone());
    log::info!("Mirrovex {} starting", env!("CARGO_PKG_VERSION"));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Mirrovex")
            .with_app_id("dev.kryvanta.mirrovex")
            .with_inner_size([1100.0, 560.0])
            .with_min_inner_size([520.0, 320.0])
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
                    .expect("bundled icon is a valid PNG"),
            ),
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
