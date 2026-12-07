//! Noise JD — native microphone denoiser (egui/eframe, no webview).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod brand;
mod native;
mod platform;
mod theme;
mod tray;

use std::sync::Arc;

use noisejd_core::{APP_NAME, Settings};

fn window_icon() -> Arc<egui::IconData> {
    let (rgba, width, height) = noisejd_brand::rgba(256);
    Arc::new(egui::IconData {
        rgba,
        width,
        height,
    })
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let start_hidden = args.iter().any(|arg| {
        matches!(
            arg.trim().to_ascii_lowercase().as_str(),
            "/minimize" | "/minimized" | "--tray" | "--minimize" | "--minimized"
        )
    });
    // Verification hook: render the UI without touching a device.
    let audio_enabled = !args.iter().any(|arg| arg == "--no-audio");
    // Native Win32/GDI+ shell (no GPU context, no per-stream threads).
    let native_ui = args.iter().any(|arg| arg == "--native-ui");

    if args.iter().any(|arg| arg == "--list-devices") {
        for device in noisejd_audio::input_devices() {
            println!("in   {}{}", device.name, if device.is_default { " (default)" } else { "" });
        }
        for device in noisejd_audio::output_devices() {
            println!("out  {}{}", device.name, if device.is_default { " (default)" } else { "" });
        }
        return Ok(());
    }

    let Some(instance) = platform::claim_single_instance() else {
        // Another Noise JD is running: bring it up instead of opening the
        // microphone twice.
        tray::signal_show();
        return Ok(());
    };
    let _instance = instance;
    tray::start_show_listener();

    if native_ui {
        if let Err(error) = native::run(audio_enabled, start_hidden) {
            eprintln!("[native] {error}");
        }
        return Ok(());
    }

    let settings = Settings::load();
    let position = settings.window_pos;
    let icon = window_icon();

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([app::WINDOW_WIDTH, app::WINDOW_HEIGHT])
        .with_resizable(false)
        .with_maximize_button(false)
        .with_title(APP_NAME)
        .with_visible(!start_hidden)
        .with_decorations(false)
        .with_app_id("noisejd");
    if let Some([x, y]) = position {
        viewport = viewport.with_position([x, y]);
    }
    viewport = viewport.with_icon(icon.clone());

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |cc| {
            let mut app = app::NoiseApp::new(cc, settings, audio_enabled);
            app.start_hidden = start_hidden;
            Ok(Box::new(app))
        }),
    )
}