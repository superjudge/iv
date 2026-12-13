use std::process::ExitCode;

use clap::Parser;
use eframe::egui;

use iv::cli::{CliArgs, spawn_detached_if_needed};
use iv::config::{default_config_path, load_or_init_config};
use iv::shoot::library::default_library_cache_path;
use iv::ui::IvApp;

fn main() -> ExitCode {
    let args = CliArgs::parse();
    match spawn_detached_if_needed(&args) {
        Ok(true) => return ExitCode::SUCCESS,
        Ok(false) => {}
        Err(err) => {
            eprintln!("iv: failed to launch detached process: {err}");
            return ExitCode::FAILURE;
        }
    }

    let max_level = std::env::var("IV_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|s| s.parse::<tracing::Level>().ok())
        .unwrap_or(tracing::Level::WARN);
    let _ = tracing_subscriber::fmt()
        .with_max_level(max_level)
        .try_init();

    let config_path = default_config_path();
    let (config, config_error) = load_or_init_config(&config_path);
    let library_cache_path = default_library_cache_path();
    let launch_target = args.folder;

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_app_id("iv")
            .with_decorations(true)
            .with_title("iv")
            .with_inner_size([1440.0, 900.0]),
        ..Default::default()
    };

    match eframe::run_native(
        "iv",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(IvApp::new(
                cc,
                launch_target,
                config,
                config_path,
                config_error,
                library_cache_path,
            )))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("iv: UI exited with error: {err}");
            ExitCode::FAILURE
        }
    }
}
