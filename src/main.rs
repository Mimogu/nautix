mod app;
mod drives;
mod fs_ops;
mod portals;
mod preview;
mod thumbs;
mod watcher;

use std::path::PathBuf;

use eframe::egui;

fn main() -> eframe::Result {
    let start_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("/"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([720.0, 440.0])
            .with_app_id("rust-fm"),
        ..Default::default()
    };

    eframe::run_native(
        "rust-fm",
        options,
        Box::new(move |cc| Ok(Box::new(app::RustFmApp::new(cc, start_dir)))),
    )
}
