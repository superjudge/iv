use std::process::ExitCode;

use clap::Parser;
use eframe::egui;

use iv::cli::{CliArgs, LaunchMode, spawn_detached_if_needed};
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
    let launch_mode = args.launch_mode();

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
            let app = match launch_mode {
                LaunchMode::Library => IvApp::new(
                    cc,
                    None,
                    config,
                    config_path,
                    config_error,
                    library_cache_path,
                ),
                LaunchMode::Shoot(folder) => IvApp::new(
                    cc,
                    Some(folder),
                    config,
                    config_path,
                    config_error,
                    library_cache_path,
                ),
                LaunchMode::Ingest(path) => {
                    let mut app = IvApp::new(
                        cc,
                        None,
                        config,
                        config_path,
                        config_error,
                        library_cache_path,
                    );
                    app.open_ingest(path);
                    app
                }
            };
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("iv: UI exited with error: {err}");
            ExitCode::FAILURE
        }
    }
}
