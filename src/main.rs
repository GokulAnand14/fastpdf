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

    let make_options = |renderer| {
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
            renderer,
            viewport,
            ..Default::default()
        }
    };

    // Prefer wgpu (DX12 flip-model on Windows) for tear/shutter-free fullscreen transitions;
    // fall back to fastframe-graphics (glow/wgpu) if wgpu cannot open a surface.
    let pdf_for_wgpu = initial_pdf.clone();
    match eframe::run_native(
        "fastpdf",
        make_options(eframe::Renderer::Wgpu),
        Box::new(move |cc| Ok(Box::new(FastPdfApp::new(cc, pdf_for_wgpu)))),
    ) {
        Ok(()) => Ok(()),
        Err(_) => fastframe_graphics::Graphics::new("fastpdf").run_native(
            || make_options(eframe::Renderer::Glow),
            move || {
                let pdf = initial_pdf.clone();
                Box::new(move |cc| Ok(Box::new(FastPdfApp::new(cc, pdf))))
            },
        ),
    }
}
