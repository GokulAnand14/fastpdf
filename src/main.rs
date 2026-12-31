#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod annotations;
mod app;
mod icons;
mod pdf_engine;
mod pdf_export;

use std::path::PathBuf;

use app::FastPdfApp;

fn main() -> eframe::Result {
    let initial_pdf = std::env::args_os().nth(1).map(PathBuf::from);
    fastframe_titlebar::init();
    fastframe_titlebar::set_enabled(true);

    let app_icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).ok();

    let make_options = move || {
        let mut viewport = egui::ViewportBuilder::default()
            .with_title("fastpdf")
            .with_decorations(!fastframe_titlebar::enabled())
            .with_maximized(true)
            .with_min_inner_size([640.0, 440.0])
            .with_drag_and_drop(true);
        if let Some(icon) = app_icon.clone() {
            viewport = viewport.with_icon(icon);
        }
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        }
    };

    // Glow initializes in ~100ms on Windows (no slow DX12/Vulkan adapter & shader startup),
    // and fastframe-graphics falls back to Wgpu automatically if OpenGL 2.0+ is unavailable.
    fastframe_graphics::Graphics::new("fastpdf").run_native(
        make_options,
        move || {
            let pdf = initial_pdf.clone();
            Box::new(move |cc| Ok(Box::new(FastPdfApp::new(cc, pdf))))
        },
    )
}
