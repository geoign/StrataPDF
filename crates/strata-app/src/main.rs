#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod convert;
mod headless;
mod instance;
mod layout;
mod ocr_ui;
mod ocrcmd;
mod print;
mod reflow_view;
mod text_font;
mod tiles;
mod translate_ui;
mod update;
mod view;

use std::path::PathBuf;
use std::sync::Arc;

fn main() -> eframe::Result {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = headless::run(&args) {
        std::process::exit(code);
    }
    env_logger::init();
    strata_core::fonts::install();
    let new_window = args.iter().any(|a| a == "--new-window");
    let files: Vec<PathBuf> = args.into_iter().filter(|a| a != "--new-window").map(PathBuf::from).collect();
    if !new_window && instance::forward_to_running(&files) {
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 900.0])
            .with_min_inner_size([480.0, 320.0])
            .with_drag_and_drop(true)
            .with_title("StrataPDF")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/strata.png")).unwrap_or_default()),
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    eframe::run_native("StrataPDF", options, Box::new(|cc| Ok(Box::new(app::StrataApp::new(cc, files)))))
}

/// Fonts of the UI: the bundled Gen Interface JP for Latin and Japanese alike, then
/// egui's built-in fonts (icons, and Latin when the bundled font is missing), then a
/// Japanese system font for whatever is still not covered.
pub fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(bytes) = text_font::ui_font() {
        fonts.font_data.insert("ui".into(), Arc::new(egui::FontData::from_owned(bytes)));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "ui".into());
        // Monospace keeps its Latin face and takes only the Japanese from here.
        fonts.families.entry(egui::FontFamily::Monospace).or_default().push("ui".into());
    }
    let names = ["Yu Gothic UI", "Meiryo UI", "Yu Gothic", "Meiryo", "MS UI Gothic", "MS Gothic"];
    if let Some((path, index)) = strata_core::fonts::find_face(&names)
        && let Ok(bytes) = std::fs::read(&path)
    {
        let data = egui::FontData { font: std::borrow::Cow::Owned(bytes), index, tweak: Default::default() };
        fonts.font_data.insert("jp".into(), Arc::new(data));
        for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(fam).or_default().push("jp".into());
        }
    }
    ctx.set_fonts(fonts);
}
