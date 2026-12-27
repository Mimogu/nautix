mod app;
mod archives;
mod bulk_rename;
mod checksum;
mod cmd_drawer;
mod content_search;
mod custom_actions;
mod diff;
mod dir_loader;
mod drives;
mod duplicates;
mod fs_ops;
mod git_status;
mod icons;
mod image_tools;
mod open_with;
mod places;
mod portals;
mod preview;
mod remote;
mod shortcuts;
mod smart_search;
mod tags;
mod templates;
mod theme;
mod thumbs;
mod transfer;
mod trash_ops;
mod watcher;

use std::path::PathBuf;

use eframe::egui;

fn print_usage() {
    println!("Usage: rust-fm [DIRECTORY] [OPTIONS]");
    println!();
    println!("Lightweight native Linux GUI file manager written in Rust with egui/eframe.");
    println!();
    println!("Arguments:");
    println!("  DIRECTORY        Start directory (default: $HOME)");
    println!();
    println!("Options:");
    println!("  -h, --help       Print this help and exit");
    println!("  -V, --version    Print version and exit");
}

fn main() -> eframe::Result {
    let mut start_dir: Option<PathBuf> = None;

    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("rust-fm {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            other => {
                let cleaned = other.strip_prefix("file://").unwrap_or(other);
                let p = PathBuf::from(cleaned);
                if p.is_dir() {
                    start_dir = Some(p);
                } else if p.is_file()
                    && let Some(parent) = p.parent()
                {
                    start_dir = Some(parent.to_path_buf());
                }
            }
        }
    }

    let explicit_start_dir = start_dir;
    let fallback_dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 780.0])
            .with_min_inner_size([740.0, 460.0])
            .with_app_id("rust-fm"),
        ..Default::default()
    };

    eframe::run_native(
        "rust-fm",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::RustFmApp::new(
                cc,
                explicit_start_dir,
                fallback_dir,
            )))
        }),
    )
}
